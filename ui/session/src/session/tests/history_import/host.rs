//! The in-memory host with import commits a test can hold or refuse.

use std::any::Any;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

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
    /// Every preview, stage, commit and cancel, as `preview <path>` or `stage <manifest id>`.
    calls: Mutex<Vec<String>>,
    /// The next such call waits until the sender is used or dropped.
    held: Mutex<HashMap<String, oneshot::Receiver<()>>>,
    /// The next such call is refused.
    refused: Mutex<HashSet<String>>,
    projects_fail: Mutex<bool>,
    projects_end_early: Mutex<bool>,
    items_end_early: Mutex<bool>,
    /// Every item is listed as skipped.
    items_are_skipped: Mutex<bool>,
    /// The answer of the next such call is lost; reads of items are `items <manifest id>`.
    lost: Mutex<HashMap<String, Loss>>,
    /// The next look for a receipt fails; the store follows every lost answer with one.
    receipt_is_lost: Mutex<bool>,
    /// Nothing reaches the host, and its event stream does not open.
    is_offline: Mutex<bool>,
    /// The host answers no call about imports, but its event stream goes on.
    is_silent: Mutex<bool>,
    /// Calls about imports reach the host and are never answered, while its event stream goes on.
    is_hanging: Mutex<bool>,
    /// Lists of manifests end early, without these.
    omitted: Mutex<HashSet<String>>,
    /// How often the manifests were listed.
    listings: Mutex<usize>,
}

/// How a call loses its answer, and with it the receipt the store then asks for.
#[derive(Default)]
pub(super) struct Loss {
    /// The host did what was asked.
    pub(super) is_done: bool,
    /// The host's own receipt comes after all, once `held` ends.
    pub(super) is_only_late: bool,
    /// The connection breaks with it, until `Setup::reconnect`.
    pub(super) breaks_link: bool,
    /// The call ends only when the sender is used or dropped.
    pub(super) held: Option<oneshot::Receiver<()>>,
}

#[derive(Default)]
struct Verdict {
    held: Option<oneshot::Receiver<()>>,
    refusal: Option<v1::Receipt>,
    is_down: bool,
    is_cut_short: bool,
    is_skipped: bool,
    is_hanging: bool,
    omitted: HashSet<String>,
    loss: Option<Loss>,
}

/// Takes what is set for `call`, or for any subject of its verb.
fn take<T>(set: &Mutex<HashMap<String, T>>, call: &str) -> Option<T> {
    let mut set = set.lock();
    let verb = call.split(' ').next().unwrap_or_default();
    set.remove(call)
        .or_else(|| set.remove(&format!("{verb} *")))
}

impl Script {
    fn judge(&self, request: &dyn Any) -> Verdict {
        let is_listing = request.is::<v1::ListImportsRequest>();
        *self.listings.lock() += usize::from(is_listing);
        let mut verdict = self.judge_call(request);
        let is_import = is_listing
            || request.is::<v1::ListImportItemsRequest>()
            || request.is::<v1::CommitImportRequest>()
            || request.is::<v1::CancelImportRequest>();
        verdict.is_hanging = is_import && *self.is_hanging.lock();
        if is_listing {
            verdict.omitted = self.omitted.lock().clone();
        }
        verdict.is_down |= *self.is_offline.lock() || (is_import && *self.is_silent.lock());
        verdict
    }

    fn judge_call(&self, request: &dyn Any) -> Verdict {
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
        if let Some(call) = request.downcast_ref::<v1::ListImportItemsRequest>() {
            let id = call.manifest_ref.as_ref().map_or("", |r| r.id.as_str());
            return Verdict {
                is_cut_short: *self.items_end_early.lock(),
                is_skipped: *self.items_are_skipped.lock(),
                loss: take(&self.lost, &format!("items {id}")),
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
        let mut refused = self.refused.lock();
        let is_refused = refused.remove(&call) || refused.remove(&format!("{verb} *"));
        drop(refused);
        let refusal = is_refused.then(|| v1::Receipt {
            client_request_id: meta.as_ref().expect("meta").client_request_id.clone(),
            phase: Some(v1::ReceiptPhase::Rejected as i32),
            issue: Some(v1::Issue {
                code: Some(v1::IssueCode::GateBlocked as i32),
                ..Default::default()
            }),
            ..Default::default()
        });
        let held = take(&self.held, &call);
        let loss = take(&self.lost, &call);
        self.calls.lock().push(call);
        Verdict {
            held,
            refusal,
            loss,
            ..Default::default()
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
    controls: ShadowControls,
}

impl ScriptedClient {
    fn answer<Q: Send + 'static, R: Send + 'static>(
        &self,
        request: Q,
        ask: impl FnOnce(&dyn AkortClient, Q) -> Rpc<R> + Send + 'static,
    ) -> Rpc<R> {
        let verdict = self.script.judge(&request);
        let inner = self.inner.clone();
        let (script, controls) = (self.script.clone(), self.controls.clone());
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
            if let Some(loss) = verdict.loss {
                if loss.is_only_late {
                    let answer = ask(inner.as_ref(), request).await;
                    if let Some(held) = loss.held {
                        held.await.ok();
                    }
                    return answer;
                }
                if loss.is_done {
                    ask(inner.as_ref(), request).await?;
                }
                if let Some(held) = loss.held {
                    held.await.ok();
                }
                // A broken link answers no question about receipts either.
                *script.receipt_is_lost.lock() = !loss.breaks_link;
                if loss.breaks_link {
                    *script.is_offline.lock() = true;
                    let cut = controls.inject(ScenarioInput::DisconnectClients);
                    cut.await.expect("the link breaks");
                }
                return Err(ClientError::Transport("answer lost".into()));
            }
            if verdict.is_hanging {
                std::future::pending::<()>().await;
            }
            let mut answer = ask(inner.as_ref(), request).await?;
            if !verdict.omitted.is_empty()
                && let Some(list) =
                    (&mut answer as &mut dyn Any).downcast_mut::<v1::ListImportsResponse>()
            {
                let id = |row: &v1::ImportManifest| row.r#ref.as_ref().map(|r| r.id.clone());
                list.rows
                    .retain(|row| id(row).is_none_or(|id| !verdict.omitted.contains(&id)));
                list.page.get_or_insert_default().has_more = true;
            }
            if verdict.is_skipped
                && let Some(list) =
                    (&mut answer as &mut dyn Any).downcast_mut::<v1::ListImportItemsResponse>()
            {
                for item in &mut list.rows {
                    item.disposition = Some(v1::ImportItemDisposition::Skipped as i32);
                    item.verified_existing_copy = None;
                }
            }
            let listed = &mut answer as &mut dyn Any;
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
                if *self.script.is_offline.lock() {
                    return Box::pin(async { Err(ClientError::Transport("host down".into())) });
                }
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
            let controls = connected.shadow.expect("shadow controls");
            let client = ScriptedClient {
                inner: connected.client,
                script: script.clone(),
                controls: controls.clone(),
            };
            let scope = DeviceScope {
                environment_id: ENV_LOCAL.to_owned(),
                principal_id: "owner-test".to_owned(),
                device_id: "desktop-local".to_owned(),
            };
            let store = AkortStore::new(Arc::new(client), scope);
            let mission_id = bootstrap_store(&store).await.expect("store bootstraps");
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

    /// Loses the answer of the next such call, for example `commit *`.
    pub(super) fn lose(&self, call: &str, loss: Loss) {
        self.script.lost.lock().insert(call.to_owned(), loss);
    }

    pub(super) fn skip_all_items(&self) {
        *self.script.items_are_skipped.lock() = true;
    }

    pub(super) fn fall_silent(&self) {
        *self.script.is_silent.lock() = true;
    }

    /// From now on calls about imports stay pending, or are answered again; those already sent stay as they are.
    pub(super) fn hang(&self, is_hanging: bool) {
        *self.script.is_hanging.lock() = is_hanging;
    }

    /// Lists of manifests end early without `ids`; with none they are whole again.
    pub(super) fn omit(&self, ids: &[&str]) {
        *self.script.omitted.lock() = ids.iter().map(|id| (*id).to_owned()).collect();
    }

    /// Lets the time of limits pass.
    pub(super) fn wait(&self, cx: &mut TestAppContext, by: Duration) {
        self.settle(cx);
        cx.executor().advance_clock(by);
        self.settle(cx);
    }

    /// Removes a committed import as another device does.
    pub(super) fn remove_on_host(&self, id: &str) {
        let current = self.manifest_ref(id);
        let copy = v1::Ref {
            kind: "imports".to_owned(),
            ..current.clone()
        };
        let remove = self.store.remove_import(copy, current.revision);
        let receipt = self.rt.block_on(remove).expect("the host answers");
        assert_eq!(
            receipt.phase,
            Some(v1::ReceiptPhase::Completed as i32),
            "{receipt:?}"
        );
    }

    pub(super) fn listings(&self) -> usize {
        *self.script.listings.lock()
    }

    /// Ends the outage of a broken link, or drops a link that stands, and waits until the journal was loaded again.
    pub(super) fn reconnect(&self, cx: &mut TestAppContext) {
        let loads = |s: &DesktopSession| s.snapshot.activity.loads;
        let before = self.session.read_with(cx, |s, _| loads(s));
        if !std::mem::take(&mut *self.script.is_offline.lock()) {
            let cut = self.controls.inject(ScenarioInput::DisconnectClients);
            self.rt.block_on(cut).expect("the link breaks");
        }
        self.until(cx, |s| loads(s) > before);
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

    /// How often the host has copied each item, over all imports.
    pub(super) fn copies(&self) -> BTreeMap<String, usize> {
        let ids: Vec<String> = self
            .store
            .snapshot()
            .import_manifests
            .keys()
            .cloned()
            .collect();
        let mut copies = BTreeMap::new();
        for id in ids {
            for item in self.read_import(&id) {
                if item.disposition == Some(v1::ImportItemDisposition::Imported as i32) {
                    *copies.entry(item.source_path).or_default() += 1;
                }
            }
        }
        copies
    }

    /// Commits the host really made.
    pub(super) fn commits_made(&self) -> u64 {
        self.controls.dispatch_count("commit_import")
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
        self.stage_with(id, v1::DuplicatePolicy::Skip, ids);
    }

    pub(super) fn stage_with(&self, id: &str, policy: v1::DuplicatePolicy, ids: Vec<String>) {
        let stage = self
            .store
            .stage_import_selected(self.manifest_ref(id), policy, ids);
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
