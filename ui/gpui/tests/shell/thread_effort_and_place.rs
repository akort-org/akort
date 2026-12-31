//! Where the agents of a new thread work and how hard its model thinks, from the form to the host.

use std::any::Any;
use std::collections::VecDeque;
use std::fs;
use std::path::Path;
use std::sync::Arc;

use akort_client::{AkortClient, AkortStore, Inbound, MemoryDeviceStorage, Rpc, v1};
use akort_client_core::{for_each_extended_unary_rpc, for_each_unary_rpc};
use akort_gpui::session::{BackgroundMode, DesktopSession};
use akort_gpui::views::home::composer_error;
use akort_gpui::views::overlays::{new_thread_error, toggle_new_thread_folder};
use akort_ui_session::test_support::TestDir;
use gpui::{Entity, TestAppContext, VisualTestContext};
use parking_lot::Mutex;
use tokio_stream::wrappers::ReceiverStream;

use crate::home_support::*;
use v1::WorktreePolicy::{IsolatedPerLane as Isolated, SharedCheckout as Shared};

const REFUSAL: &str =
    "/srv/app has no commit yet; commit at least once or use a shared mission instead";
const NOTE: &str = "home-composer-worktree-note";
const USE_FOLDER: &str = "home-use-project-folder";
const HERE: &str = "env-here";
const THERE: &str = "env-there";

#[derive(Default)]
struct Host {
    projects: Vec<v1::Project>,
    /// Reasons for which the next launches are refused.
    refusals: Mutex<VecDeque<String>>,
    created: Mutex<Vec<v1::CreateMissionRequest>>,
}

impl Host {
    fn answer(&self, request: &dyn Any) -> Option<Box<dyn Any>> {
        if request.is::<v1::ListProjectRecordsRequest>() {
            return Some(Box::new(v1::ListProjectRecordsResponse {
                rows: self.projects.clone(),
                page: Some(v1::PageInfo::default()),
                at: None,
            }));
        }
        let request = request.downcast_ref::<v1::CreateMissionRequest>()?;
        self.created.lock().push(request.clone());
        let refused = self.refusals.lock().pop_front();
        let phase = if refused.is_some() {
            v1::ReceiptPhase::Rejected
        } else {
            v1::ReceiptPhase::Completed
        };
        Some(Box::new(v1::Receipt {
            client_request_id: request
                .meta
                .as_ref()
                .map_or_else(String::new, |meta| meta.client_request_id.clone()),
            phase: Some(phase as i32),
            issue: refused.map(|reason| v1::Issue {
                code: Some(v1::IssueCode::GateBlocked as i32),
                provider: Some(v1::ProviderError {
                    reason_code: reason,
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        }))
    }

    /// The only launch since the last call.
    fn sent(&self) -> v1::CreateMissionRequest {
        let mut created = std::mem::take(&mut *self.created.lock());
        assert_eq!(created.len(), 1, "one launch");
        created.remove(0)
    }
}

/// Answers launches and the project list itself; the shadow host does the rest.
struct HostClient {
    inner: Arc<dyn AkortClient>,
    host: Arc<Host>,
}

macro_rules! answer {
    ($self:ident, $method:ident, $request:ident, $resp:ident) => {{
        let answered = $self.host.answer(&$request);
        match answered.and_then(|answer| answer.downcast::<v1::$resp>().ok()) {
            Some(answer) => Box::pin(std::future::ready(Ok(*answer))),
            None => $self.inner.$method($request),
        }
    }};
}

macro_rules! impl_extended {
    ($( $module:ident :: $client:ident { $( $method:ident => $rpc:ident ( $req:ident ) -> $resp:ident ; )* } )*) => {
        $($(
            fn $method(&self, request: v1::$req) -> Rpc<v1::$resp> {
                answer!(self, $method, request, $resp)
            }
        )*)*
    };
}

macro_rules! impl_host_client {
    ($( $module:ident :: $client:ident { $( $method:ident ( $req:ident ) -> $resp:ident ; )* } )*) => {
        impl AkortClient for HostClient {
            $($(
                fn $method(&self, request: v1::$req) -> Rpc<v1::$resp> {
                    answer!(self, $method, request, $resp)
                }
            )*)*

            for_each_extended_unary_rpc!(impl_extended);

            fn sync_events(&self, outbound: ReceiverStream<v1::ClientFrame>) -> Rpc<Inbound> {
                self.inner.sync_events(outbound)
            }
        }
    };
}
for_each_unary_rpc!(impl_host_client);

/// A project on this machine whose agents work in `folder`.
fn project_at(id: &str, folder: &Path) -> v1::Project {
    let mut row = project(id, id);
    row.workspace_ref = Some(v1::Ref {
        kind: "dir_binding".to_owned(),
        id: folder.display().to_string(),
        ..Default::default()
    });
    row
}

fn repository(dir: &Path, with_commit: bool) {
    for part in ["objects", "refs/heads"] {
        fs::create_dir_all(dir.join(".git").join(part)).expect("a git folder");
    }
    fs::write(dir.join(".git/HEAD"), "ref: refs/heads/main\n").expect("HEAD");
    if with_commit {
        let hash = "0123456789abcdef0123456789abcdef01234567";
        fs::write(dir.join(".git/refs/heads/main"), hash).expect("a branch");
    }
}

fn open(
    cx: &mut TestAppContext,
    projects: Vec<v1::Project>,
    prepare: impl FnOnce(&mut DesktopSession),
) -> (Entity<DesktopSession>, VisualTestContext, Arc<Host>) {
    let host = Arc::new(Host {
        projects,
        ..Default::default()
    });
    let (session, vcx) = open_home(cx, false, |session| {
        let client = Arc::new(HostClient {
            inner: session.store.client(),
            host: host.clone(),
        });
        let scope = session.store.scope().clone();
        let store = AkortStore::with_storage(client, scope, Arc::new(MemoryDeviceStorage::new()));
        let listed = session.rt.block_on(store.refresh_projects());
        listed.expect("projects");
        session.snapshot = store.snapshot();
        session.store = store;
        session.background = Some(BackgroundMode::new(false));
        prepare(session);
    });
    (session, vcx, host)
}

fn is_shown(vcx: &mut VisualTestContext, selector: &'static str) -> bool {
    vcx.debug_bounds(selector).is_some()
}

/// Types `text` into the focused form and starts it.
fn start(session: &Entity<DesktopSession>, vcx: &mut VisualTestContext, text: &str) {
    vcx.simulate_input(text);
    vcx.simulate_keystrokes("enter");
    vcx.run_until_parked();
    settle(session, vcx, |s| !s.new_thread_submitting);
}

#[gpui::test]
fn home_starts_each_project_where_its_agents_can_work(cx: &mut TestAppContext) {
    let dir = TestDir::new();
    let at = |name: &str| dir.path().join(name);
    fs::create_dir_all(at("plain")).expect("a folder");
    repository(&at("fresh"), false);
    fs::create_dir_all(at("linked")).expect("a folder");
    fs::write(at("linked/.git"), "gitdir: elsewhere\n").expect("a git file");
    repository(&at("good"), true);
    fs::create_dir_all(at("good/app")).expect("a subfolder");
    let cases = [
        ("plain", at("plain"), Shared),
        ("fresh", at("fresh"), Shared),
        ("linked", at("linked"), Shared),
        ("app", at("good/app"), Isolated),
    ];
    let projects = cases.iter().map(|(id, folder, _)| project_at(id, folder));
    let (session, mut vcx, host) = open(cx, projects.collect(), |_| {});
    for (id, _, policy) in cases {
        click(&mut vcx, leak(format!("home-filter-{id}")));
        click(&mut vcx, "home-composer-field");
        assert_eq!(is_shown(&mut vcx, NOTE), policy == Shared, "{id}");
        start(&session, &mut vcx, "Go");
        assert_eq!(host.sent().worktree_policy, Some(policy as i32), "{id}");
    }
}

#[gpui::test]
fn a_refused_separate_copy_keeps_the_text_and_offers_the_project_folder(cx: &mut TestAppContext) {
    let dir = TestDir::new();
    repository(dir.path(), true);
    let projects = vec![project_at("app", dir.path())];
    let (session, mut vcx, host) = open(cx, projects, |_| {});
    let error = |vcx: &mut VisualTestContext| session.update(vcx, |_, cx| composer_error(cx));

    host.refusals.lock().push_back(REFUSAL.to_owned());
    click(&mut vcx, "home-composer-field");
    start(&session, &mut vcx, "Keep this");
    assert_eq!(host.sent().worktree_policy, Some(Isolated as i32));
    assert_eq!(draft(&mut vcx), "Keep this");
    assert!(error(&mut vcx).is_some_and(|shown| shown.contains(REFUSAL)));
    vcx.simulate_input(" text");
    vcx.run_until_parked();
    assert!(error(&mut vcx).is_some(), "it still needs a decision");

    click(&mut vcx, USE_FOLDER);
    assert!(!is_shown(&mut vcx, USE_FOLDER));
    assert_eq!(error(&mut vcx), None);
    assert!(host.created.lock().is_empty(), "the owner starts it");
    click(&mut vcx, "home-start-thread");
    settle(&session, &mut vcx, |s| !s.new_thread_submitting);
    let sent = host.sent();
    assert_eq!(sent.worktree_policy, Some(Shared as i32));
    assert_eq!(draft(&mut vcx), "");
}

#[gpui::test]
fn the_dialog_keeps_its_form_after_a_refusal(cx: &mut TestAppContext) {
    let dir = TestDir::new();
    repository(dir.path(), true);
    let projects = vec![project_at("app", dir.path())];
    let (session, mut vcx, host) = open(cx, projects, |_| {});
    session.update(&mut vcx, |s, cx| s.open_new_thread_popover(cx));
    vcx.run_until_parked();
    host.refusals.lock().push_back(REFUSAL.to_owned());
    start(&session, &mut vcx, "Keep this");
    assert_eq!(host.sent().worktree_policy, Some(Isolated as i32));
    let shown = session.update(&mut vcx, |s, cx| {
        assert!(s.new_thread_popover_open);
        new_thread_error(cx)
    });
    assert!(shown.is_some_and(|shown| shown.contains(REFUSAL)));

    click(&mut vcx, "new-thread-use-project-folder");
    click(&mut vcx, "new-thread-submit");
    settle(&session, &mut vcx, |s| !s.new_thread_submitting);
    let sent = host.sent();
    assert_eq!(sent.worktree_policy, Some(Shared as i32));
    assert!(sent.title.is_some_and(|title| title == "Keep this"));
}

#[gpui::test]
fn two_folders_start_in_the_project_folder(cx: &mut TestAppContext) {
    let dir = TestDir::new();
    repository(dir.path(), true);
    let folders = ["api", "web"].map(|name| dir.path().join(name).display().to_string());
    let mut app = project_at("app", dir.path());
    app.settings = Some(v1::ProjectSettings {
        tracked_folders: folders
            .iter()
            .map(|path| v1::TrackedFolder {
                path: path.clone(),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    });
    let (session, mut vcx, host) = open(cx, vec![app], |_| {});
    session.update(&mut vcx, |s, cx| s.open_new_thread_popover(cx));
    vcx.run_until_parked();
    assert!(!is_shown(&mut vcx, "new-thread-worktree-note"));
    session.update(&mut vcx, |_, cx| {
        for folder in &folders {
            toggle_new_thread_folder(folder, cx);
        }
    });
    vcx.run_until_parked();
    assert!(is_shown(&mut vcx, "new-thread-worktree-note"));
    start(&session, &mut vcx, "Go");
    let sent = host.sent();
    assert_eq!(sent.worktree_policy, Some(Shared as i32));
    assert_eq!(sent.target_folders, folders);
}

/// One model on two hosts, which publish different efforts.
fn two_hosts(session: &mut DesktopSession) {
    let model = |host: &str, efforts: &[&str]| v1::Model {
        harness_key: "codex".to_owned(),
        model_key: "gpt".to_owned(),
        label: "GPT".to_owned(),
        host_environment_id: host.to_owned(),
        effort_keys: efforts.iter().map(|key| (*key).to_owned()).collect(),
        ..Default::default()
    };
    let harness = v1::Harness {
        harness_key: "codex".to_owned(),
        connection: Some(v1::HarnessConnection::Connected as i32),
        ..Default::default()
    };
    let pool = v1::Pool {
        pool_key: "pool".to_owned(),
        harness_key: "codex".to_owned(),
        ..Default::default()
    };
    let account = v1::Account {
        harness_key: "codex".to_owned(),
        status: Some(v1::AccountLifecycleStatus::AccountStatusActive as i32),
        health: Some(v1::AccountHealth::Healthy as i32),
        ..Default::default()
    };
    let models = [
        ("codex/gpt".to_owned(), model(HERE, &["low", "high"])),
        ("codex:env-there/gpt".to_owned(), model(THERE, &["max"])),
    ];
    let snapshot = Arc::make_mut(&mut session.snapshot);
    snapshot.environment_id = HERE.to_owned();
    snapshot.models = Arc::new(models.into());
    snapshot.harnesses = Arc::new([("codex".to_owned(), harness)].into());
    snapshot.pools = Arc::new([("pool".to_owned(), pool)].into());
    snapshot.accounts = Arc::new([("account".to_owned(), account)].into());
}

#[gpui::test]
fn a_chosen_effort_reaches_the_new_thread_and_is_marked_on_another_host(cx: &mut TestAppContext) {
    let dir = TestDir::new();
    let projects = vec![project_at("app", dir.path())];
    let (session, mut vcx, host) = open(cx, projects, two_hosts);
    session.update(&mut vcx, |s, cx| s.open_new_thread_popover(cx));
    vcx.run_until_parked();
    click(&mut vcx, "new-thread-effort:Effort: Default");
    click(&mut vcx, "new-thread-effort:Effort: Low");
    assert!(is_shown(&mut vcx, "new-thread-effort:Effort: High"));

    click(&mut vcx, "new-thread-route-chip");
    let marked = "new-thread-effort:Effort: High (not supported)";
    assert!(is_shown(&mut vcx, marked));
    vcx.simulate_input("Go");
    click(&mut vcx, "new-thread-submit");
    assert!(host.created.lock().is_empty());
    assert!(session.update(&mut vcx, |_, cx| new_thread_error(cx).is_some()));

    click(&mut vcx, "new-thread-route-chip");
    click(&mut vcx, "new-thread-submit");
    settle(&session, &mut vcx, |s| !s.new_thread_submitting);
    let route = host.sent().initial_route.expect("a route");
    assert_eq!(route.environment_id, HERE);
    assert_eq!(route.effort_key.as_deref(), Some("high"));
}
