// SPDX-License-Identifier: AGPL-3.0-only
//! A live daemon on loopback gRPC, the stores connected to it, and the rows they hold.

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use akort_client::{
    AkortStore, BackendMode, Collection, DeviceScope, GrpcAuth, InterestPhase, InterestSpec,
    StoreSnapshot, connect_with_auth,
};
use akort_daemon_runtime::daemon::{AkortDaemon, DaemonConfig};
use akort_daemon_runtime::fixture::ids;
use akort_proto::v1;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use super::source::SIDE_STEP;
use crate::common::{TestDir, assert_accepted, clock, shutdown};

const LIMIT: Duration = Duration::from_secs(30);
const DEVICE: &str = "desktop-local";
pub const PROJECT_VIEW: &str = "project";
/// The page size the desktop opens its interests with.
pub const UI_PAGE: u32 = 200;

/// Every wait of these tests; a hang fails with what was waited for.
pub async fn within<T>(what: &str, wait: impl Future<Output = T>) -> T {
    match tokio::time::timeout(LIMIT, wait).await {
        Ok(value) => value,
        Err(_) => panic!("timed out: {what}"),
    }
}

pub struct Host {
    pub daemon: Arc<AkortDaemon>,
    endpoint: String,
    stop: oneshot::Sender<()>,
    server: JoinHandle<()>,
    _dir: TestDir,
}

impl Host {
    pub async fn start() -> Self {
        let dir = TestDir::new("umcode-round-trip");
        let daemon = AkortDaemon::open(
            DaemonConfig::new(dir.path())
                .with_environment(ids::ENV_LOCAL, ids::ENV_LOCAL)
                .with_clock(clock())
                .with_account_providers(akort_daemon_harness::test_support::account_port())
                .with_trusted_local_device(Some(DEVICE.to_owned())),
        )
        .expect("open daemon");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let endpoint = format!("grpc://{}", listener.local_addr().expect("address"));
        let (stop, stopped) = oneshot::channel::<()>();
        let serving =
            akort_daemon_runtime::server::serve_with_shutdown(listener, daemon.clone(), async {
                let _ = stopped.await;
            });
        let server = tokio::spawn(async { serving.await.expect("serve") });
        Self {
            daemon,
            endpoint,
            stop,
            server,
            _dir: dir,
        }
    }

    /// A started store without any interest.
    pub async fn store(&self) -> AkortStore {
        let auth = GrpcAuth::new("owner", DEVICE, self.daemon.owner_session_token());
        let mode = BackendMode::parse(&self.endpoint).expect("mode");
        let connected = within("connect", connect_with_auth(mode, Some(auth)))
            .await
            .expect("connect");
        let store = AkortStore::new(
            connected.client,
            DeviceScope {
                environment_id: ids::ENV_LOCAL.to_owned(),
                principal_id: "principal-owner".to_owned(),
                device_id: DEVICE.to_owned(),
            },
        );
        store.start();
        store
    }

    pub async fn stop(self, stores: &[&AkortStore]) {
        for store in stores {
            store.close();
        }
        let _ = self.stop.send(());
        within("server stop", self.server).await.expect("join");
        shutdown(self.daemon);
    }
}

pub async fn until(
    store: &AkortStore,
    what: &str,
    pred: impl Fn(&StoreSnapshot) -> bool + Send + 'static,
) -> Arc<StoreSnapshot> {
    within(what, store.wait_for(pred)).await.expect("store")
}

pub async fn open_environment(store: &AkortStore) {
    store.open_environment_interest();
    live(store, "environment").await;
}

/// Everything of one project, as `Collection::All` narrowed to it.
pub async fn open_project_view(store: &AkortStore, project_id: &str, page_size: u32) {
    let target = v1::Target {
        project_id: Some(project_id.to_owned()),
        ..Default::default()
    };
    open(store, PROJECT_VIEW, Collection::All, target, page_size).await;
}

/// The subtree interest the desktop opens for a mission.
pub async fn open_tree(store: &AkortStore, mission: &v1::Mission) {
    let mission_id = id(&mission.r#ref);
    let target = v1::Target {
        mission_id: Some(mission_id.to_owned()),
        entity_id: Some(mission.root_id.clone()),
        ..Default::default()
    };
    let name = format!("tree-{mission_id}");
    open(store, &name, Collection::Agents, target, UI_PAGE).await;
}

pub async fn open_thread(store: &AkortStore, thread_id: &str) {
    let target = v1::Target {
        thread_id: Some(thread_id.to_owned()),
        ..Default::default()
    };
    open(store, thread_id, Collection::Transcript, target, UI_PAGE).await;
}

async fn open(
    store: &AkortStore,
    name: &str,
    collection: Collection,
    target: v1::Target,
    page_size: u32,
) {
    store.open_interest(InterestSpec {
        interest_id: name.to_owned(),
        collection,
        target,
        filter: String::new(),
        page_size,
    });
    live(store, name).await;
}

async fn live(store: &AkortStore, name: &str) {
    let interest = name.to_owned();
    until(store, name, move |snapshot| {
        snapshot.interest(&interest).is_some_and(|status| {
            status.phase == InterestPhase::Live && status.applied_cursor.is_some()
        })
    })
    .await;
}

/// Creates a project for the folder `root`, which is where an import looks for an existing one.
pub async fn create_project(store: &AkortStore, root: &str) -> String {
    let workspace = v1::Ref {
        kind: "workspace".into(),
        id: root.to_owned(),
        ..Default::default()
    };
    let settings = v1::ProjectSettings::default();
    let upsert = store.upsert_project(None, "Shared folder", Some(workspace), settings, None);
    let created = within("create project", upsert).await;
    result_of(created.expect("create project")).id
}

/// Previews, stages and commits as the import wizard does; returns the copy that removal takes.
pub async fn import(store: &AkortStore, path: &str) -> (v1::Ref, v1::Ref) {
    let source = v1::Ref {
        kind: "t3_code".into(),
        id: path.to_owned(),
        ..Default::default()
    };
    let previewed = within("preview", store.preview_import(source)).await;
    let mut manifest = result_of(previewed.expect("preview"));
    manifest.revision = 1;
    let policy = v1::DuplicatePolicy::Skip;
    let staged = within("stage", store.stage_import(manifest.clone(), policy)).await;
    result_of(staged.expect("stage"));
    manifest.revision = 2;
    let committed = within("commit", store.commit_import(manifest.clone())).await;
    let copy = result_of(committed.expect("commit"));
    manifest.revision = 3;
    (manifest, copy)
}

pub async fn remove(store: &AkortStore, manifest: &v1::Ref, copy: v1::Ref) {
    let removed = within("remove", store.remove_import(copy, manifest.revision)).await;
    assert_accepted(&removed.expect("remove"));
}

fn result_of(receipt: v1::Receipt) -> v1::Ref {
    assert_accepted(&receipt);
    receipt.result.expect("result")
}

pub fn id(r: &Option<v1::Ref>) -> &str {
    r.as_ref().map_or("", |r| &r.id)
}

/// Every row an import can write that a store keeps; transcripts are compared by thread.
#[derive(Debug, Clone, PartialEq)]
pub struct Rows {
    pub projects: BTreeMap<String, v1::Project>,
    pub missions: BTreeMap<String, v1::Mission>,
    pub agents: BTreeMap<String, v1::Agent>,
    pub nodes: BTreeMap<String, v1::PlanNode>,
    pub edges: BTreeMap<String, v1::Edge>,
    pub findings: BTreeMap<String, v1::Finding>,
    pub prs: BTreeMap<String, v1::PullRequest>,
}

impl Rows {
    pub fn of(snapshot: &StoreSnapshot) -> Self {
        Self {
            projects: (*snapshot.projects).clone(),
            missions: (*snapshot.missions).clone(),
            agents: (*snapshot.agents).clone(),
            nodes: (*snapshot.plan_nodes).clone(),
            edges: (*snapshot.plan_edges).clone(),
            findings: (*snapshot.findings).clone(),
            prs: (*snapshot.prs).clone(),
        }
    }

    /// The part of an environment that a view of one project shows.
    pub fn in_project(&self, snapshot: &StoreSnapshot, project_id: &str) -> Self {
        let mut rows = self.clone();
        rows.projects.retain(|id, _| id == project_id);
        rows.missions
            .retain(|_, mission| mission.project_id == project_id);
        let missions = &rows.missions;
        let ours = |agent: &str| {
            let mission = snapshot.agent_mission(agent);
            mission.is_some_and(|id| missions.contains_key(&id))
        };
        rows.agents.retain(|id, _| ours(id));
        // A node without an owner names no mission on the wire; the other project has just one.
        rows.nodes.retain(|_, node| {
            let is_shared = node.owner.is_empty() && node.title.as_deref() != Some(SIDE_STEP);
            is_shared || ours(&node.owner)
        });
        let nodes = &rows.nodes;
        rows.edges
            .retain(|_, edge| nodes.contains_key(&edge.dependent_id));
        rows.findings
            .retain(|_, finding| nodes.contains_key(&finding.lane_id));
        rows.prs.retain(|_, pr| nodes.contains_key(&pr.lane_id));
        rows
    }

    pub fn stored(daemon: &AkortDaemon) -> Self {
        fn keyed<'a, T: Clone + 'a>(
            rows: impl Iterator<Item = &'a T>,
            key: impl Fn(&T) -> &str,
        ) -> BTreeMap<String, T> {
            rows.map(|row| (key(row).to_owned(), row.clone())).collect()
        }
        daemon.read(|s| Self {
            projects: keyed(s.rows::<v1::Project>().values(), |row| id(&row.r#ref)),
            missions: keyed(s.rows::<v1::Mission>().values(), |row| id(&row.r#ref)),
            agents: keyed(s.rows::<v1::Agent>().values(), |row| id(&row.r#ref)),
            nodes: keyed(s.rows::<v1::PlanNode>().values(), |row| &row.id),
            edges: keyed(s.rows::<v1::Edge>().values(), |row| id(&row.r#ref)),
            findings: keyed(s.rows::<v1::Finding>().values(), |row| id(&row.r#ref)),
            prs: keyed(s.rows::<v1::PullRequest>().values(), |row| id(&row.r#ref)),
        })
    }

    fn sizes(&self) -> [usize; 7] {
        [
            self.projects.len(),
            self.missions.len(),
            self.agents.len(),
            self.nodes.len(),
            self.edges.len(),
            self.findings.len(),
            self.prs.len(),
        ]
    }

    pub fn assert_none_left(&self, project_id: &str) {
        let kept: Vec<&String> = self.projects.keys().collect();
        assert_eq!(kept, [project_id], "only the owner's own project stays");
        assert_eq!(self.sizes(), [1, 0, 0, 0, 0, 0, 0], "{self:#?}");
    }
}

/// Waits until `store` holds as many rows as `expected`, then compares them.
pub async fn until_rows(store: &AkortStore, who: &str, expected: &Rows) -> Arc<StoreSnapshot> {
    let sizes = expected.sizes();
    let reached = store.wait_for(move |snapshot| Rows::of(snapshot).sizes() == sizes);
    let Ok(snapshot) = tokio::time::timeout(LIMIT, reached).await else {
        let held = Rows::of(&store.snapshot()).sizes();
        panic!("{who} holds {held:?} rows, not {sizes:?}");
    };
    let snapshot = snapshot.expect("store");
    assert_eq!(&Rows::of(&snapshot), expected, "{who}");
    snapshot
}

/// `(speaker, text)` of the loaded rows of a thread, in order.
pub fn transcript(snapshot: &StoreSnapshot, thread_id: &str) -> Vec<(i32, String)> {
    let rows = snapshot.thread_transcript(thread_id).into_iter();
    rows.map(|item| match &item.body {
        Some(v1::transcript_item::Body::Text(text)) => {
            assert!(!item.turn_id.is_empty(), "a row without a turn is a wake");
            (text.author_role.expect("speaker"), text.text.clone())
        }
        other => panic!("{other:?}"),
    })
    .collect()
}

#[track_caller]
pub fn assert_sound(snapshot: &StoreSnapshot) {
    assert_eq!(snapshot.rejected_malformed_events, 0);
    assert!(snapshot.truncated_lists.is_empty());
    for kind in ["projects", "requests", "transcript"] {
        assert!(!snapshot.stale.contains(kind), "{kind} was refused");
    }
    for interest in snapshot.interests.iter() {
        assert_eq!(interest.phase, InterestPhase::Live, "{interest:?}");
    }
}
