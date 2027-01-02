use std::any::Any;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use akort_client::shadow::atlas::ENV_LOCAL;
use akort_client::shadow::{ScenarioInput, ShadowControls};
use akort_client::{
    AkortClient, AkortStore, BackendMode, ClientError, DeviceScope, Inbound, MemoryDeviceStorage,
    Rpc, connect,
};
use akort_client_core::{for_each_extended_unary_rpc, for_each_unary_rpc};
use akort_ui_session::session::{
    ManagementView, OnboardingBatchPhase, OnboardingStep, WorkspaceImportOp, bootstrap_store,
};
use akort_ui_session::test_support::test_session;
use gpui::{AppContext as _, Entity, TestAppContext};
use parking_lot::Mutex;
use tokio::sync::Semaphore;
use tokio_stream::StreamExt as _;
use tokio_stream::wrappers::ReceiverStream;

use super::super::detect::{DetectedImportSource, DetectedLocalRepo};
use super::super::scan::{LocalDiscovery, ensure_scan_with};
use super::super::workspace_data::{try_add_folder_path, workspace_picker_summary};
use super::super::workspace_ops::{
    build_workspace_import_plan, refused_restage, trigger_workspace_import,
    trigger_workspace_import_with_advance,
};
use super::super::{WorkspacePickerSummary, set_selected_workspace_paths};
use super::*;

const LISTS: &str = "list imports";
const ITEMS: &str = "list items";
const RECEIPT: &str = "receipt";
const STAGE: &str = "stage import";
const COMMIT: &str = "commit import";

/// Counts the import requests of a session and answers the ones a test names in its own way.
#[derive(Default)]
struct Host {
    refused: Mutex<Vec<String>>,
    asked: Mutex<Vec<String>>,
    /// Requests of this name fail once that many were answered.
    failing_after: Mutex<Option<(&'static str, usize)>>,
    /// Requests of these names reach the host only when the test opens their gate.
    gates: Mutex<HashMap<&'static str, Arc<Semaphore>>>,
    /// The host acts on previews, but its answers never arrive.
    loses_answers: AtomicBool,
    caps_lists: AtomicBool,
    /// The event stream loses the receipts too.
    hides_receipts: AtomicBool,
    previews: Mutex<Vec<v1::PreviewImportRequest>>,
}

impl Host {
    fn answer<R: Send + 'static>(
        &self,
        request: &dyn Any,
        ask: impl FnOnce() -> Rpc<R> + Send + 'static,
    ) -> Rpc<R> {
        let preview = request.downcast_ref::<v1::PreviewImportRequest>();
        let name = if request.is::<v1::ListImportsRequest>() {
            LISTS.to_owned()
        } else if request.is::<v1::ListImportItemsRequest>() {
            ITEMS.to_owned()
        } else if request.is::<v1::ReceiptQuery>() {
            RECEIPT.to_owned()
        } else if request.is::<v1::StageImportRequest>() {
            STAGE.to_owned()
        } else if request.is::<v1::CommitImportRequest>() {
            COMMIT.to_owned()
        } else if let Some(preview) = preview {
            self.previews.lock().push(preview.clone());
            preview.source_ref.as_ref().expect("a source").kind.clone()
        } else {
            return ask();
        };
        self.asked.lock().push(name.clone());
        let count = self.asked.lock().iter().filter(|n| **n == name).count();
        let is_worn = self
            .failing_after
            .lock()
            .is_some_and(|(failing, after)| failing == name && count > after);
        let down = || ClientError::Transport("host down".into());
        if is_worn || self.refused.lock().contains(&name) {
            return Box::pin(async move { Err(down()) });
        }
        let gate = self.gates.lock().get(name.as_str()).cloned();
        let is_lost = preview.is_some() && self.loses_answers.load(Ordering::SeqCst);
        let is_capped = self.caps_lists.load(Ordering::SeqCst);
        Box::pin(async move {
            if let Some(gate) = gate {
                gate.acquire().await.expect("the gate stays").forget();
            }
            let mut answer = ask().await?;
            if is_lost {
                return Err(down());
            }
            let list = (&mut answer as &mut dyn Any).downcast_mut::<v1::ListImportsResponse>();
            if let Some(list) = list.filter(|_| is_capped) {
                list.page.get_or_insert_default().has_more = true;
            }
            Ok(answer)
        })
    }
}

fn is_receipt(frame: &v1::ServerFrame) -> bool {
    matches!(&frame.frame, Some(v1::server_frame::Frame::Delta(delta)) if delta.event.as_ref()
        .is_some_and(|event| matches!(event.change, Some(v1::event::Change::Receipt(_)))))
}

struct ScriptedClient {
    inner: Arc<dyn AkortClient>,
    host: Arc<Host>,
}

macro_rules! impl_extended {
    ($( $module:ident :: $client:ident { $( $method:ident => $rpc:ident ( $req:ident ) -> $resp:ident ; )* } )*) => {
        $($(
            fn $method(&self, request: v1::$req) -> Rpc<v1::$resp> {
                let (asked, inner) = (request.clone(), self.inner.clone());
                self.host.answer(&asked, move || inner.$method(request))
            }
        )*)*
    };
}

macro_rules! impl_scripted_client {
    ($( $module:ident :: $client:ident { $( $method:ident ( $req:ident ) -> $resp:ident ; )* } )*) => {
        impl AkortClient for ScriptedClient {
            $($(
                fn $method(&self, request: v1::$req) -> Rpc<v1::$resp> {
                    let (asked, inner) = (request.clone(), self.inner.clone());
                    self.host.answer(&asked, move || inner.$method(request))
                }
            )*)*

            for_each_extended_unary_rpc!(impl_extended);

            fn sync_events(&self, outbound: ReceiverStream<v1::ClientFrame>) -> Rpc<Inbound> {
                let (opening, host) = (self.inner.sync_events(outbound), self.host.clone());
                Box::pin(async move {
                    let frames = opening.await?.filter(move |frame| {
                        let is_hiding = host.hides_receipts.load(Ordering::SeqCst);
                        !is_hiding || !frame.as_ref().is_ok_and(is_receipt)
                    });
                    Ok(Box::pin(frames) as Inbound)
                })
            }
        }
    };
}
for_each_unary_rpc!(impl_scripted_client);

/// A live session whose requests only move while a test pumps them.
pub(in super::super) struct Live {
    client: Arc<dyn AkortClient>,
    storage: Arc<MemoryDeviceStorage>,
    host: Arc<Host>,
    shadow: ShadowControls,
    rt: Arc<tokio::runtime::Runtime>,
    pub(in super::super) session: Entity<DesktopSession>,
}

impl Live {
    pub(in super::super) fn open(cx: &mut TestAppContext) -> Self {
        // Single-threaded: GPUI's test scheduler rejects wakes from other threads.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        let rt = Arc::new(rt);
        let connected = rt
            .block_on(connect(BackendMode::Shadow))
            .expect("shadow connects");
        Self::launch(
            cx,
            rt,
            connected.client,
            connected.shadow.expect("shadow controls"),
            Arc::default(),
            Arc::new(MemoryDeviceStorage::new()),
        )
    }

    /// The app again, on the same host and device storage; requests of the first one stay on their way.
    fn relaunch(&self, cx: &mut TestAppContext) -> Self {
        Self::launch(
            cx,
            self.rt.clone(),
            self.client.clone(),
            self.shadow.clone(),
            self.host.clone(),
            self.storage.clone(),
        )
    }

    fn launch(
        cx: &mut TestAppContext,
        rt: Arc<tokio::runtime::Runtime>,
        client: Arc<dyn AkortClient>,
        shadow: ShadowControls,
        host: Arc<Host>,
        storage: Arc<MemoryDeviceStorage>,
    ) -> Self {
        let scripted = ScriptedClient {
            inner: client.clone(),
            host: host.clone(),
        };
        let scope = DeviceScope {
            environment_id: ENV_LOCAL.to_owned(),
            principal_id: "owner-test".to_owned(),
            device_id: "desktop-local".to_owned(),
        };
        let store = AkortStore::with_storage(Arc::new(scripted), scope, storage.clone());
        let mission_id = rt.block_on(async {
            let mission_id = bootstrap_store(&store).await.expect("store bootstraps");
            // Like the app: an outbox that cannot be resolved in time does not stop the launch.
            let restored = store.restore_outbox();
            tokio::time::timeout(Duration::from_millis(50), restored)
                .await
                .ok();
            mission_id
        });
        let session = cx
            .new(|cx| DesktopSession::new(rt.clone(), store, None, "test", mission_id, false, cx));
        let live = Self {
            client,
            storage,
            host,
            shadow,
            rt,
            session,
        };
        live.pump(cx);
        // A lookup of the start-up may still be on its way, and a later question joins it.
        live.host.asked.lock().retain(|name| name == RECEIPT);
        live
    }

    /// Holds requests of this name back until the gate gets permits.
    pub(in super::super) fn hold(&self, name: &'static str) -> Arc<Semaphore> {
        let gate = Arc::new(Semaphore::new(0));
        self.host.gates.lock().insert(name, gate.clone());
        gate
    }

    /// Lets later requests of this name pass; the ones already held stay held.
    pub(in super::super) fn unhold(&self, name: &str) {
        self.host.gates.lock().remove(name);
    }

    fn preview(&self, cx: &mut TestAppContext, kind: ImportSourceKind) {
        let path = source(kind).full_path;
        self.update(cx, |s, cx| preview_manually(s, kind, &path, cx));
    }

    fn error(&self, cx: &mut TestAppContext) -> Option<String> {
        self.update(cx, |s, _| s.last_error.clone())
    }

    /// Manifests on the host, whatever the session knows.
    fn hosted(&self) -> usize {
        let list = self.client.list_imports(v1::ListImportsRequest::default());
        self.rt.block_on(list).expect("listed").rows.len()
    }

    pub(in super::super) fn pump(&self, cx: &mut TestAppContext) {
        cx.run_until_parked();
        self.rt.block_on(async {
            for _ in 0..50 {
                tokio::task::yield_now().await;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        });
        cx.run_until_parked();
    }

    pub(in super::super) fn update<R>(
        &self,
        cx: &mut TestAppContext,
        edit: impl FnOnce(&mut DesktopSession, &mut Context<DesktopSession>) -> R,
    ) -> R {
        self.session.update(cx, edit)
    }

    pub(in super::super) fn drive(&self, cx: &mut TestAppContext) {
        self.update(cx, |s, cx| drive_discovery(s, cx));
    }

    fn restart(&self, cx: &mut TestAppContext) {
        self.update(cx, restart_discovery);
    }

    pub(in super::super) fn summary(&self, cx: &mut TestAppContext) -> WorkspacePickerSummary {
        self.update(cx, |s, cx| workspace_picker_summary(s, cx))
    }

    /// Never drives discovery itself, so a run that needs a render to go on fails here.
    pub(in super::super) fn settle(&self, cx: &mut TestAppContext) -> WorkspacePickerSummary {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            self.pump(cx);
            let summary = self.summary(cx);
            if !summary.scanning {
                return summary;
            }
            assert!(Instant::now() < deadline, "stuck: {summary:?}");
        }
    }

    pub(in super::super) fn count(&self, name: &str) -> usize {
        let asked = self.host.asked.lock();
        asked.iter().filter(|asked| *asked == name).count()
    }

    pub(in super::super) fn refuse(&self, names: &[&str]) {
        *self.host.refused.lock() = names.iter().map(|name| (*name).to_owned()).collect();
    }

    /// Lets the host preview a source.
    pub(in super::super) fn seed(&self, kind: ImportSourceKind) {
        let item = r#"{"source_path":"/src/x#t1","turns":[{"assistant":false,"text":"hi"}]}"#;
        self.seed_path(
            kind.as_ref_kind(),
            source(kind).full_path,
            vec![item.to_owned()],
        );
    }

    pub(in super::super) fn seed_for_workspace(
        &self,
        kind: ImportSourceKind,
        workspace_root: &str,
    ) {
        let item = format!(
            r#"{{"source_path":"/src/x#t1","workspace_root":"{workspace_root}","turns":[{{"assistant":false,"text":"hi"}}]}}"#
        );
        self.seed_path(kind.as_ref_kind(), source(kind).full_path, vec![item]);
    }

    /// Lets the host import a folder; one that is not on this disk is asked for as a `dir`.
    pub(in super::super) fn seed_folder(&self, kind: &str, path: &str) {
        self.seed_path(kind, path.to_owned(), Vec::new());
    }

    fn seed_path(&self, kind: &str, path: String, item_ids: Vec<String>) {
        self.rt
            .block_on(self.shadow.inject(ScenarioInput::SeedImportSource {
                kind: kind.to_owned(),
                path,
                fingerprint: "fp".to_owned(),
                title: String::new(),
                item_ids,
            }))
            .expect("the source is seeded");
    }

    /// Finishes the scan that `start` begins with `found` instead of what this machine holds.
    pub(in super::super) fn scan_finds(
        &self,
        cx: &mut TestAppContext,
        found: LocalDiscovery,
        start: impl FnOnce(&mut TestAppContext),
    ) {
        let hold = cx.update(|cx| {
            let scan = &mut ui_state(cx).scan;
            scan.invalidate();
            scan.begin().expect("no scan runs")
        });
        start(cx);
        drop(hold);
        self.update(cx, |_, cx| ensure_scan_with(move || found, cx));
        cx.run_until_parked();
    }

    fn manifests(&self, cx: &mut TestAppContext) -> usize {
        self.update(cx, |s, _| s.import_manifests().len())
    }

    /// Pumps until the host was asked for `name` `count` times.
    fn wait_for(&self, cx: &mut TestAppContext, name: &str, count: usize) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while self.count(name) < count {
            assert!(Instant::now() < deadline, "`{name}` was not asked for");
            self.pump(cx);
        }
    }

    fn selected(&self, cx: &mut TestAppContext) -> Vec<String> {
        let mut paths: Vec<_> =
            cx.update(|cx| ui_state(cx).selected_paths.iter().cloned().collect());
        paths.sort();
        paths
    }
}

fn source(kind: ImportSourceKind) -> DetectedImportSource {
    let path = format!("/src/{}", kind.as_ref_kind());
    DetectedImportSource {
        kind,
        display_path: path.clone(),
        full_path: path,
    }
}

pub(in super::super) struct TempRepoDir {
    root: std::path::PathBuf,
    path: String,
}

impl TempRepoDir {
    pub(in super::super) fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!("akort-onb-test-{}", uuid::Uuid::now_v7()));
        let dir = root.join(name);
        std::fs::create_dir_all(&dir).expect("temp repo dir");
        let path = dir.to_string_lossy().into_owned();
        Self { root, path }
    }

    pub(in super::super) fn path(&self) -> &str {
        &self.path
    }
}

impl Drop for TempRepoDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

pub(in super::super) fn found_paths(
    kinds: &[ImportSourceKind],
    repos: &[(&str, &str)],
) -> LocalDiscovery {
    let now = chrono::Utc::now().timestamp_millis();
    LocalDiscovery {
        sources: kinds.iter().copied().map(source).collect(),
        repos: repos
            .iter()
            .map(|(name, path)| DetectedLocalRepo {
                canonical_path: (*path).to_owned(),
                display_name: (*name).to_owned(),
                modified_at_ms: Some(now),
            })
            .collect(),
        ..LocalDiscovery::default()
    }
}

pub(in super::super) fn found(kinds: &[ImportSourceKind], repos: &[&str]) -> LocalDiscovery {
    let now = chrono::Utc::now().timestamp_millis();
    LocalDiscovery {
        sources: kinds.iter().copied().map(source).collect(),
        repos: repos
            .iter()
            .map(|name| DetectedLocalRepo {
                canonical_path: format!("/repos/{name}"),
                display_name: (*name).to_owned(),
                modified_at_ms: Some(now),
            })
            .collect(),
        ..LocalDiscovery::default()
    }
}

fn a_ref(id: &str) -> v1::Ref {
    v1::Ref {
        id: id.to_owned(),
        ..Default::default()
    }
}

fn statuses(summary: &WorkspacePickerSummary) -> [DiscoveryStatus; 4] {
    let statuses: Vec<_> = summary.discovery.sources.iter().map(|s| s.status).collect();
    statuses.try_into().expect("four sources")
}

use DiscoveryStatus::{Done, Failed, NotFound};
use ImportSourceKind::{ClaudeCode, Codex, T3Code};

#[gpui::test]
fn sources_settle_without_a_render_and_only_a_failed_one_is_previewed_again(
    cx: &mut TestAppContext,
) {
    let live = Live::open(cx);
    live.seed(ClaudeCode);
    let on_disk = || found(&[ClaudeCode, Codex], &["a"]);
    live.scan_finds(cx, on_disk(), |cx| live.drive(cx));
    assert!(
        live.selected(cx).is_empty(),
        "nothing is selected before the end"
    );
    let summary = live.settle(cx);
    assert_eq!(statuses(&summary), [Done, NotFound, Done, Failed]);
    assert_eq!(summary.discovery.failed_labels(), ["Codex"]);
    assert_eq!(live.selected(cx), ["/repos/a"]);
    live.drive(cx);
    live.pump(cx);
    assert_eq!((live.count("claude_code"), live.count("codex")), (1, 1));

    live.seed(Codex);
    live.scan_finds(cx, on_disk(), |cx| live.restart(cx));
    assert!(live.summary(cx).scanning);
    let summary = live.settle(cx);
    assert_eq!(statuses(&summary), [Done, NotFound, Done, Done]);
    assert_eq!((live.count("claude_code"), live.count("codex")), (1, 2));
    assert_eq!(live.update(cx, |s, _| s.import_manifests().len()), 2);
}

#[gpui::test]
fn no_source_is_previewed_while_the_saved_imports_are_unknown(cx: &mut TestAppContext) {
    let live = Live::open(cx);
    live.seed(T3Code);
    live.refuse(&[LISTS]);
    live.scan_finds(cx, found(&[T3Code], &["a"]), |cx| live.drive(cx));
    let summary = live.settle(cx);
    assert_eq!(statuses(&summary), [Done, Failed, NotFound, NotFound]);
    assert_eq!(
        summary.discovery.failed_labels(),
        ["T3 Code", "Saved imports"]
    );
    assert_eq!(live.count("t3_code"), 0);
    assert_eq!(live.selected(cx), ["/repos/a"], "the rest still works");

    live.refuse(&[]);
    live.scan_finds(cx, found(&[T3Code], &[]), |cx| live.restart(cx));
    assert_eq!(statuses(&live.settle(cx))[1], Done);
    assert_eq!(live.count("t3_code"), 1);

    live.refuse(&[ITEMS]);
    live.scan_finds(cx, found(&[T3Code], &[]), |cx| live.restart(cx));
    assert_eq!(
        live.settle(cx).discovery.failed_labels(),
        ["T3 Code", "Saved imports"]
    );
    live.scan_finds(cx, found(&[], &[]), |cx| live.restart(cx));
    assert_eq!(
        live.settle(cx).discovery.failed_labels(),
        ["T3 Code", "Saved imports"],
        "its folder is gone, but its import is not"
    );
    assert_eq!(live.count("t3_code"), 1);
}

#[gpui::test]
fn a_source_path_that_cannot_be_asked_for_fails(cx: &mut TestAppContext) {
    let live = Live::open(cx);
    let mut on_disk = found(&[Codex], &[]);
    on_disk.sources[0].full_path = "/src/../codex".to_owned();
    live.scan_finds(cx, on_disk, |cx| live.drive(cx));
    assert_eq!(live.settle(cx).discovery.failed_labels(), ["Codex"]);
    assert_eq!(live.count("codex"), 0);
}

#[gpui::test]
fn known_imports_without_a_source_settle_after_one_list(cx: &mut TestAppContext) {
    let live = Live::open(cx);
    live.shadow.seed_onboarding_imports();
    live.drive(cx);
    let summary = live.settle(cx);
    assert_eq!(statuses(&summary), [Done, NotFound, NotFound, NotFound]);
    assert_eq!((live.count(LISTS), live.count(ITEMS)), (1, 3));

    cx.update(|cx| ui_state(cx).discovery.clear());
    live.drive(cx);
    live.settle(cx);
    assert_eq!(
        (live.count(LISTS), live.count(ITEMS)),
        (2, 3),
        "their items are loaded already"
    );
    live.restart(cx);
    live.settle(cx);
    assert_eq!((live.count(LISTS), live.count(ITEMS)), (3, 6));
}

#[gpui::test]
fn a_refresh_waits_for_the_preview_it_interrupts(cx: &mut TestAppContext) {
    let live = Live::open(cx);
    live.seed(Codex);
    let on_disk = || found(&[Codex], &["a"]);
    live.scan_finds(cx, on_disk(), |cx| live.drive(cx));
    let deadline = Instant::now() + Duration::from_secs(5);
    while !live.update(cx, |_, cx| run_mut(cx).is_preview_awaited()) {
        assert!(Instant::now() < deadline, "no preview");
        live.rt.block_on(tokio::task::yield_now());
        cx.run_until_parked();
    }
    live.scan_finds(cx, on_disk(), |cx| live.restart(cx));
    assert!(live.summary(cx).scanning);
    assert_eq!(statuses(&live.settle(cx)), [Done, NotFound, NotFound, Done]);
    assert_eq!(live.count("codex"), 1);
    assert_eq!(live.update(cx, |s, _| s.import_manifests().len()), 1);
}

#[gpui::test]
fn a_refresh_during_the_scan_scans_again(cx: &mut TestAppContext) {
    let live = Live::open(cx);
    live.update(cx, |s, cx| {
        ensure_scan_with(|| found(&[], &["stale"]), cx);
        drive_discovery(s, cx);
        restart_discovery(s, cx);
        restart_discovery(s, cx);
    });
    let summary = live.settle(cx);
    assert_eq!(summary.total_discovered, 0, "the older scan is not used");
    assert_eq!(statuses(&summary)[0], Done);
}

#[gpui::test]
fn a_scan_that_panics_settles_as_failed(cx: &mut TestAppContext) {
    let live = Live::open(cx);
    live.update(cx, |s, cx| {
        ensure_scan_with(|| panic!("broken disk"), cx);
        drive_discovery(s, cx);
    });
    let summary = live.settle(cx);
    assert_eq!(statuses(&summary), [Failed; 4]);
    assert_eq!(summary.discovery.checked_sources(), 4);

    live.restart(cx);
    assert_eq!(statuses(&live.settle(cx))[0], Done, "a refresh tries again");
}

#[gpui::test]
fn the_default_selection_is_applied_once_and_keeps_an_added_folder(cx: &mut TestAppContext) {
    let live = Live::open(cx);
    live.scan_finds(cx, found(&[], &["a"]), |cx| live.drive(cx));
    assert!(live.update(cx, |s, cx| try_add_folder_path(s, "/tmp/akort-added", cx)));
    assert_eq!(live.selected(cx), ["/tmp/akort-added"]);
    live.update(cx, |s, cx| {
        let (plan, selected) = build_workspace_import_plan(s, cx);
        assert!(plan.open.is_empty() && plan.history.is_empty() && selected == 0);
        assert_eq!(trigger_workspace_import(s, cx), 0);
        assert_eq!(
            s.onboarding_workspaces_batch.phase,
            OnboardingBatchPhase::Idle
        );
    });
    live.settle(cx);
    assert_eq!(live.selected(cx), ["/repos/a", "/tmp/akort-added"]);
    assert_eq!(
        live.update(cx, |s, cx| build_workspace_import_plan(s, cx).1),
        2
    );

    cx.update(|cx| ui_state(cx).discovered = Some(found(&[], &["a", "late"])));
    live.drive(cx);
    live.summary(cx);
    assert_eq!(live.selected(cx), ["/repos/a", "/tmp/akort-added"]);

    live.scan_finds(cx, found(&[], &["b"]), |cx| live.restart(cx));
    live.settle(cx);
    assert_eq!(
        live.selected(cx),
        ["/repos/b", "/tmp/akort-added"],
        "an untouched selection follows the refresh"
    );
}

#[gpui::test]
fn an_edited_selection_survives_a_refresh(cx: &mut TestAppContext) {
    let live = Live::open(cx);
    live.scan_finds(cx, found(&[], &["a", "b"]), |cx| live.drive(cx));
    live.settle(cx);
    cx.update(|cx| set_selected_workspace_paths(["/repos/b".to_owned()], cx));
    live.scan_finds(cx, found(&[], &["a", "b", "c"]), |cx| live.restart(cx));
    live.settle(cx);
    assert_eq!(live.selected(cx), ["/repos/b"]);
    assert!(cx.update(|cx| ui_state(cx).user_edited_selection));
}

#[gpui::test]
fn another_session_on_screen_keeps_its_selection(cx: &mut TestAppContext) {
    let (first, second) = (Live::open(cx), Live::open(cx));
    first.scan_finds(cx, found(&[], &["a"]), |cx| {
        first.drive(cx);
        second.drive(cx);
    });
    assert!(!first.settle(cx).scanning);
    assert!(first.selected(cx).is_empty(), "`second` is on screen");
    second.settle(cx);
    assert_eq!(second.selected(cx), ["/repos/a"]);
    cx.update(|cx| ui_state(cx).selected_paths.clear());
    first.drive(cx);
    assert_eq!(first.selected(cx), ["/repos/a"]);
}

#[gpui::test]
fn a_shadow_session_is_settled_from_the_start(cx: &mut TestAppContext) {
    let session = test_session(cx, false);
    let summary = session.update(cx, |s, cx| {
        drive_discovery(s, cx);
        workspace_picker_summary(s, cx)
    });
    assert!(!summary.scanning);
    assert_eq!(statuses(&summary), [Done; 4]);
    assert_eq!(summary.discovery.completed_steps, 5);
    let never_scanned = |cx: &mut TestAppContext| {
        cx.run_until_parked();
        cx.update(|cx| {
            let st = ui_state(cx);
            st.discovered.is_none() && st.scan.begin().is_some()
        })
    };
    assert!(never_scanned(cx), "showing it scans nothing");
    session.update(cx, restart_discovery);
    assert!(never_scanned(cx), "refreshing it scans nothing");
    let summary = session.update(cx, |s, cx| workspace_picker_summary(s, cx));
    assert!(!summary.scanning);

    let live = Live::open(cx);
    live.shadow.seed_onboarding_imports();
    live.drive(cx);
    live.settle(cx);
    session.update(cx, |s, cx| {
        s.snapshot = live.session.read(cx).snapshot.clone();
        assert!(!s.import_manifests().is_empty());
        drive_discovery(s, cx);
    });
    let is_followed = |cx: &mut TestAppContext, session: &Entity<DesktopSession>| {
        cx.update(|cx| ui_state(cx).discovery.contains_key(&session.entity_id()))
    };
    assert!(is_followed(cx, &live.session));
    assert!(
        !is_followed(cx, &session),
        "the end of a live scan must not wake it"
    );
}

struct LastStep(Entity<DesktopSession>);

impl gpui::Render for LastStep {
    fn render(&mut self, _: &mut gpui::Window, cx: &mut Context<Self>) -> impl gpui::IntoElement {
        let layout = akort_ui_kit::layout::compute_layout(1512.0, 960.0, false, false);
        self.0.update(cx, |session, cx| {
            crate::onboarding::render_onboarding(session, &layout, cx)
        })
    }
}

#[gpui::test]
fn the_last_step_alone_finishes_discovery(cx: &mut TestAppContext) {
    let live = Live::open(cx);
    live.update(cx, |s, cx| {
        s.open_management(Some(ManagementView::Onboarding(OnboardingStep::Launch)), cx);
    });
    cx.add_window_view(|_, _| LastStep(live.session.clone()));
    assert!(!live.settle(cx).scanning);
    assert_eq!(live.count(LISTS), 1);
}

#[path = "discovery/failure_tests.rs"]
mod failures;
#[path = "discovery/manual_tests.rs"]
mod manual;
#[path = "discovery/order_tests.rs"]
mod order;
#[path = "discovery/preview_tests.rs"]
mod previews;
#[path = "discovery/relaunch_tests.rs"]
mod relaunch;
