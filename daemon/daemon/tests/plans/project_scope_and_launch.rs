// SPDX-License-Identifier: AGPL-3.0-only
//! Regression tests for Round 2 daemon fixes: project-scoped listing, import ordering,
//! 128-folder launch manifest transport, and `SetProjectRepo` project revision events.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use crate::common;
use akort_client::v1;
#[cfg(target_os = "linux")]
use akort_daemon_containment::containment::{
    ContainmentError, ContainmentPolicy, LAUNCH_CONTEXT_DIR, SpawnIo, WorkerSandboxSpec,
    ensure_agent_socket_dir, planned_bwrap_mount_args, probe_containment_available,
    spawn_contained,
};
use akort_daemon_kernel::session::SessionKey;
use akort_daemon_runtime::daemon::AkortDaemon;
use akort_daemon_runtime::fixture::ids::ENV_LOCAL;
use akort_daemon_runtime::server::AkortService;
use akort_daemon_workspace::harness::workspace::{
    ENV_FOLDERS_MANIFEST, ENV_TARGET_FOLDERS, ENV_TRACKED_FOLDERS, LaunchSpecSource,
    MAX_LAUNCH_FOLDERS_ENV_BYTES, WorkspaceResolver,
};
use akort_rpc::v1::event_stream_service_client::EventStreamServiceClient;
use akort_rpc::v1::mission_service_server::MissionService;
use akort_rpc::v1::plan_service_server::PlanService;
use akort_rpc::v1::pr_service_server::PrService;
use akort_rpc::v1::project_service_server::ProjectService;
use akort_rpc::v1::routing_service_server::RoutingService;
use common::*;
use tokio_stream::StreamExt;
use tonic::Code;

const DEADLINE: Duration = Duration::from_secs(15);
type Sub = (
    tokio::sync::mpsc::Sender<v1::ClientFrame>,
    tonic::Streaming<v1::ServerFrame>,
);

struct Live {
    daemon: Arc<AkortDaemon>,
    svc: AkortService,
    ch: tonic::transport::Channel,
    auth: OwnerAuth,
    stop: tokio::sync::oneshot::Sender<()>,
    server: tokio::task::JoinHandle<Result<(), akort_daemon_kernel::error::DaemonError>>,
}

impl Live {
    async fn start(dir: &TestDir) -> Self {
        let daemon = open_plain(dir, ENV_LOCAL, clock());
        let svc = AkortService::new(daemon.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (stop, rx) = tokio::sync::oneshot::channel();
        let d = daemon.clone();
        let server = tokio::spawn(akort_daemon_runtime::server::serve_with_shutdown(
            listener,
            d,
            async {
                let _ = rx.await;
            },
        ));
        let ep = tonic::transport::Endpoint::from_shared(url).unwrap();
        let ch = ep.connect().await.unwrap();
        let auth = owner_auth(&daemon);
        Self {
            daemon,
            svc,
            ch,
            auth,
            stop,
            server,
        }
    }
    fn req<T>(&self, v: T) -> tonic::Request<T> {
        owner_request(&self.daemon, v)
    }
    async fn submit_ok<C: akort_daemon_runtime::daemon::Command>(&self, cmd: C) -> v1::Receipt {
        let r = self.daemon.submit(&owner(), cmd).await.unwrap();
        assert_accepted(&r);
        r
    }
    async fn upsert(&self, pid: &str, tracked: &[String]) {
        let tracked_folders = tracked
            .iter()
            .map(|p| v1::TrackedFolder {
                path: p.clone(),
                name: String::new(),
            })
            .collect();
        let settings = (!tracked.is_empty()).then_some(v1::ProjectSettings {
            tracked_folders,
            ..Default::default()
        });
        let req = v1::UpsertProjectRequest {
            meta: meta(pt(pid), 0),
            name: pid.into(),
            settings,
            ..Default::default()
        };
        self.submit_ok(req).await;
    }
    async fn mk_mission(&self, pid: &str, title: &str, target_folders: Vec<String>) -> String {
        let req = v1::CreateMissionRequest {
            meta: meta(pt(pid), 0),
            title: Some(title.into()),
            target_folders,
            runtime_mode: Some(v1::RuntimeMode::FullAccess as i32),
            interaction_mode: Some(v1::InteractionMode::Default as i32),
            worktree_policy: Some(v1::WorktreePolicy::SharedCheckout as i32),
            ..Default::default()
        };
        self.submit_ok(req).await.result.unwrap().id
    }
    async fn set_repo(&self, pid: &str, root: &Path) {
        self.submit_ok(v1::SetProjectRepoRequest {
            meta: meta(local(), 0),
            project_id: pid.into(),
            repo_root: root.to_str().unwrap().into(),
        })
        .await;
    }
    async fn proj_rev_cursor(&self, pid: &str) -> (u64, u64) {
        let req = self.req(v1::GetProjectRequest {
            target: Some(pt(pid)),
        });
        let resp = self.svc.get_project(req).await.unwrap().into_inner();
        (
            resp.project.unwrap().r#ref.unwrap().revision,
            resp.at.unwrap().cursor,
        )
    }
    async fn sub(&self, id: &str, pid: &str, col: &str, after: u64) -> Sub {
        self.sub_req(v1::SubscribeRequest {
            interest_id: id.into(),
            generation: 1,
            target: Some(pt(pid)),
            collection: col.into(),
            after_cursor: Some(after),
            stream_epoch: Some(self.daemon.stream_epoch().into()),
            ..Default::default()
        })
        .await
    }
    async fn sub_req(&self, req: v1::SubscribeRequest) -> Sub {
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        let mut client =
            EventStreamServiceClient::with_interceptor(self.ch.clone(), self.auth.clone());
        let inbound = tokio_stream::wrappers::ReceiverStream::new(rx);
        let mut stream = client.sync_events(inbound).await.unwrap().into_inner();
        tx.send(v1::ClientFrame {
            frame: Some(v1::client_frame::Frame::Subscribe(req)),
        })
        .await
        .unwrap();
        let first = tokio::time::timeout(DEADLINE, stream.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(matches!(
            first.frame,
            Some(v1::server_frame::Frame::Ready(_))
        ));
        (tx, stream)
    }
    async fn shutdown(self) {
        let _ = self.stop.send(());
        self.server.await.unwrap().unwrap();
        shutdown(self.daemon);
    }
}

fn pt(id: &str) -> v1::Target {
    v1::Target {
        project_id: Some(id.into()),
        ..local()
    }
}
fn pwin(id: &str, page_size: u32, page_token: &str) -> Option<v1::Window> {
    let page = Some(v1::PageRequest {
        page_size,
        page_token: page_token.into(),
    });
    Some(v1::Window {
        target: Some(pt(id)),
        page,
        ..Default::default()
    })
}
fn canon(d: &TestDir) -> PathBuf {
    akort_daemon_kernel::fsutil::strip_windows_verbatim(&std::fs::canonicalize(d.path()).unwrap())
}
fn rids<T>(rows: Vec<T>, pick: impl Fn(&T) -> &Option<v1::Ref>) -> Vec<String> {
    rows.iter()
        .map(|r| pick(r).as_ref().unwrap().id.clone())
        .collect()
}
fn read_json(path: &Path) -> serde_json::Value {
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

macro_rules! list_rows {
    ($live:expr, $method:ident, $req:expr) => {
        $live
            .svc
            .$method($live.req($req))
            .await
            .unwrap()
            .into_inner()
            .rows
    };
}

#[tokio::test]
async fn project_scoped_lists_filter_missions_and_owned_collections() {
    let dir = TestDir::new("proj-scope-lists");
    let live = Live::start(&dir).await;
    live.upsert("proj-a", &[]).await;
    live.upsert("proj-b", &[]).await;
    let m_a1 = live.mk_mission("proj-a", "A1", vec![]).await;
    let m_a2 = live.mk_mission("proj-a", "A2", vec![]).await;
    let m_b1 = live.mk_mission("proj-b", "B1", vec![]).await;
    let (a_root, b_root) = live.daemon.read(|s| {
        (
            s.get::<v1::Mission>(&m_a1).unwrap().root_id.clone(),
            s.get::<v1::Mission>(&m_b1).unwrap().root_id.clone(),
        )
    });
    let (ma, mb, ar, br) = (m_a1.clone(), m_b1.clone(), a_root.clone(), b_root.clone());
    live.daemon
        .host(move |tx| {
            for (t, mid, root) in [("a", &ma, &ar), ("b", &mb, &br)] {
                let (n1, n2) = (format!("n-{t}-1"), format!("n-{t}-2"));
                for n in [&n1, &n2] {
                    let meta = akort_daemon_kernel::state::NodeMeta {
                        mission_id: mid.clone(),
                        ..Default::default()
                    };
                    tx.internal().nodes.insert(n.clone(), meta);
                    tx.put(v1::PlanNode {
                        id: n.clone(),
                        revision: 1,
                        title: Some(n.clone()),
                        ..Default::default()
                    });
                }
                let env = tx.env.to_owned();
                let mk = |k: &str, id: &str| {
                    Some(v1::Ref {
                        kind: k.into(),
                        id: id.into(),
                        revision: 1,
                        environment_id: env.clone(),
                    })
                };
                tx.put(v1::Edge {
                    r#ref: mk("edges", &format!("e-{t}")),
                    dependent_id: n2,
                    prerequisite_id: n1.clone(),
                    ..Default::default()
                });
                tx.put(v1::Finding {
                    r#ref: mk("findings", &format!("f-{t}")),
                    lane_id: n1.clone(),
                    source_lane_id: n1.clone(),
                    summary: t.into(),
                    ..Default::default()
                });
                tx.put(v1::PullRequest {
                    r#ref: mk("prs", &format!("pr-{t}")),
                    lane_id: n1,
                    repo_id: t.into(),
                    number: 1,
                    ..Default::default()
                });
                tx.put(v1::Wave {
                    r#ref: mk("waves", &format!("w-{t}")),
                    parent_id: root.clone(),
                    ..Default::default()
                });
                tx.put(v1::OwnerRequest {
                    r#ref: mk("requests", &format!("r-{t}")),
                    source_id: root.clone(),
                    ..Default::default()
                });
                tx.put(v1::Pin {
                    r#ref: mk("pins", root),
                    agent_id: root.clone(),
                    account_key: format!("ak-{t}"),
                    ..Default::default()
                });
                tx.put(v1::RouteEvent {
                    r#ref: mk("route_events", &format!("re-{t}")),
                    agent_id: root.clone(),
                    ..Default::default()
                });
            }
            Ok(())
        })
        .await
        .unwrap()
        .unwrap();

    let p1 = live
        .svc
        .list_missions(live.req(v1::ListMissionsRequest {
            window: pwin("proj-a", 1, ""),
        }))
        .await
        .unwrap()
        .into_inner();
    let tok = p1.page.as_ref().unwrap().next_page_token.clone();
    assert_eq!(
        (p1.rows.len(), p1.rows[0].project_id.as_str()),
        (1, "proj-a")
    );
    let p2 = live
        .svc
        .list_missions(live.req(v1::ListMissionsRequest {
            window: pwin("proj-a", 1, &tok),
        }))
        .await
        .unwrap()
        .into_inner();
    let mut got = rids(vec![p1.rows[0].clone(), p2.rows[0].clone()], |m| &m.r#ref);
    let mut exp = vec![m_a1, m_a2];
    got.sort();
    exp.sort();
    assert_eq!(got, exp);
    let bad = live
        .svc
        .list_missions(live.req(v1::ListMissionsRequest {
            window: pwin("proj-b", 1, &tok),
        }))
        .await
        .unwrap_err();
    assert_eq!(bad.code(), Code::InvalidArgument);

    let w = pwin("proj-a", 50, "");
    assert_eq!(
        rids(
            list_rows!(live, list_waves, v1::ListWavesRequest { window: w.clone() }),
            |x| &x.r#ref
        ),
        vec!["w-a"]
    );
    assert_eq!(
        rids(
            list_rows!(
                live,
                list_requests,
                v1::ListRequestsRequest { window: w.clone() }
            ),
            |x| &x.r#ref
        ),
        vec!["r-a"]
    );
    let nodes = list_rows!(live, list_nodes, v1::ListNodesRequest { window: w.clone() });
    assert_eq!(
        nodes.iter().map(|n| n.id.as_str()).collect::<Vec<_>>(),
        vec!["n-a-1", "n-a-2"]
    );
    assert_eq!(
        rids(
            list_rows!(live, list_edges, v1::ListEdgesRequest { window: w.clone() }),
            |x| &x.r#ref
        ),
        vec!["e-a"]
    );
    assert_eq!(
        rids(
            list_rows!(
                live,
                list_findings,
                v1::ListFindingsRequest { window: w.clone() }
            ),
            |x| &x.r#ref
        ),
        vec!["f-a"]
    );
    assert_eq!(
        rids(
            list_rows!(live, list_prs, v1::ListPrsRequest { window: w.clone() }),
            |x| &x.r#ref
        ),
        vec!["pr-a"]
    );
    let pins = list_rows!(
        live,
        list_pins,
        v1::ListPinsRequest {
            window: w.clone(),
            ..Default::default()
        }
    );
    assert_eq!(
        pins.iter().map(|p| p.agent_id.as_str()).collect::<Vec<_>>(),
        vec![a_root.as_str()]
    );
    assert_eq!(
        rids(
            list_rows!(
                live,
                list_route_history,
                v1::ListRouteHistoryRequest {
                    window: w,
                    ..Default::default()
                }
            ),
            |x| &x.r#ref
        ),
        vec!["re-a"]
    );
    live.shutdown().await;
}

#[tokio::test]
async fn imported_mission_delivers_mission_agent_and_transcript_for_project_scope_live_and_replay()
{
    let (st, r1d, r2d, src) = (
        TestDir::new("is"),
        TestDir::new("ir1"),
        TestDir::new("ir2"),
        TestDir::new("it3"),
    );
    let (r1, r2) = (canon(&r1d), canon(&r2d));
    std::fs::create_dir_all(r1.join(".git")).unwrap();
    std::fs::create_dir_all(r2.join(".git")).unwrap();
    let db = rusqlite::Connection::open(src.path().join("statev2.sqlite")).unwrap();
    db.execute_batch(&format!(
        "CREATE TABLE projection_projects (project_id TEXT PRIMARY KEY, title TEXT, workspace_root TEXT, default_model_selection_json TEXT);
         CREATE TABLE projection_threads (thread_id TEXT PRIMARY KEY, project_id TEXT, title TEXT, model_selection_json TEXT, created_at TEXT, updated_at TEXT, archived_at TEXT);
         CREATE TABLE projection_thread_messages (message_id TEXT PRIMARY KEY, thread_id TEXT, role TEXT, text TEXT, created_at TEXT);
         CREATE INDEX idx_projection_thread_messages_thread_created_id ON projection_thread_messages(thread_id, created_at, message_id);
         INSERT INTO projection_projects VALUES ('p1','P1','{}',NULL), ('p2','P2','{}',NULL);
         INSERT INTO projection_threads VALUES ('t1','p1','T1',NULL,'2026-06-01T10:00:00Z','2026-06-01T10:01:00Z',NULL), ('t2','p2','T2',NULL,'2026-06-01T10:00:00Z','2026-06-01T10:01:00Z',NULL);
         INSERT INTO projection_thread_messages VALUES ('m1','t1','user','Hi p1','2026-06-01T10:00:01Z'), ('m2','t2','user','Hi p2','2026-06-01T10:00:02Z');",
        r1.display(),
        r2.display()
    ))
    .unwrap();
    drop(db);

    let live = Live::start(&st).await;
    live.upsert("proj-p1", &[]).await;
    live.upsert("proj-p2", &[]).await;
    live.set_repo("proj-p1", &r1).await;
    live.set_repo("proj-p2", &r2).await;
    let (_, before) = live.proj_rev_cursor("proj-p1").await;
    let (ltx, mut lstream) = live.sub("imp-live", "proj-p1", "*", before).await;

    let sref = Some(v1::Ref {
        kind: "t3_code".into(),
        id: canon(&src).to_str().unwrap().into(),
        ..Default::default()
    });
    let mref = live
        .submit_ok(v1::PreviewImportRequest {
            meta: meta(local(), 0),
            source_ref: sref,
        })
        .await
        .result;
    let stg = v1::StageImportRequest {
        meta: meta(local(), 1),
        manifest_ref: mref.clone(),
        duplicate_policy: Some(v1::DuplicatePolicy::Skip as i32),
        ..Default::default()
    };
    live.submit_ok(stg).await;
    live.submit_ok(v1::CommitImportRequest {
        meta: meta(local(), 2),
        manifest_ref: mref,
    })
    .await;

    let (p1_root, p2_root) = live.daemon.read(|s| {
        let root = |p: &str| {
            s.rows::<v1::Mission>()
                .values()
                .find(|m| m.project_id == p)
                .unwrap()
                .root_id
                .clone()
        };
        (root("proj-p1"), root("proj-p2"))
    });
    async fn check(stream: &mut tonic::Streaming<v1::ServerFrame>, p1: &str, p2: &str) {
        let (mut m, mut a, mut t) = (false, false, false);
        for _ in 0..24 {
            let Some(Ok(f)) = tokio::time::timeout(DEADLINE, stream.next()).await.unwrap() else {
                break;
            };
            if let Some(v1::server_frame::Frame::Delta(d)) = f.frame
                && let Some(v1::Event {
                    change: Some(c), ..
                }) = d.event
            {
                match c {
                    v1::event::Change::Mission(x) => {
                        assert_eq!(x.project_id, "proj-p1");
                        m = true;
                    }
                    v1::event::Change::Agent(x) => {
                        let id = x.r#ref.unwrap().id;
                        assert_ne!(id, p2);
                        a |= id == p1;
                    }
                    v1::event::Change::TranscriptItem(x) => {
                        assert_ne!(x.thread_id, format!("thread-{p2}"));
                        t |= x.thread_id == format!("thread-{p1}");
                    }
                    _ => {}
                }
                if m && a && t {
                    break;
                }
            }
        }
        assert!(
            m && a && t,
            "expected imported Mission, Agent, and TranscriptItem for proj-p1"
        );
    }
    check(&mut lstream, &p1_root, &p2_root).await;
    drop(ltx);
    let (rtx, mut rstream) = live.sub("imp-replay", "proj-p1", "*", before).await;
    check(&mut rstream, &p1_root, &p2_root).await;
    drop(rtx);
    live.shutdown().await;
}

#[tokio::test]
async fn multirepo_launch_uses_inline_env_when_small_and_secure_manifest_for_128_folders() {
    let (st, sm, bg) = (
        TestDir::new("ls"),
        TestDir::new("lsm"),
        TestDir::new("l128"),
    );
    let mk_dirs = |base: &Path, count: usize, prefix: &str| -> Vec<String> {
        (0..count)
            .map(|i| {
                let p = base.join(format!("{prefix}-{i:03}"));
                std::fs::create_dir(&p).unwrap();
                p.to_str().unwrap().into()
            })
            .collect()
    };
    let small = mk_dirs(&canon(&sm), 2, "s");
    let deep = canon(&bg).join("x".repeat(80)).join("y".repeat(80));
    std::fs::create_dir_all(&deep).unwrap();
    let big = mk_dirs(&deep, 128, "repo");
    assert!(serde_json::to_string(&big).unwrap().len() > MAX_LAUNCH_FOLDERS_ENV_BYTES);

    let live = Live::start(&st).await;
    live.upsert("proj-sm", &small).await;
    live.upsert("proj-128", &big).await;
    let m_sm = live.mk_mission("proj-sm", "S", small.clone()).await;
    let m_one = live.mk_mission("proj-128", "O", vec![big[0].clone()]).await;
    let m_all = live.mk_mission("proj-128", "A", big.clone()).await;
    let resolver = WorkspaceResolver::new([])
        .unwrap()
        .with_state_dir(st.path());
    let spec = |mid: &str| {
        live.daemon.read(|s| {
            let agent_id = s.get::<v1::Mission>(mid).unwrap().root_id.clone();
            let key = SessionKey {
                agent_id,
                harness_key: "h".into(),
                provider_key: "p".into(),
                account_key: "a".into(),
            };
            resolver.launch_spec(s, &key).unwrap()
        })
    };

    let ss = spec(&m_sm);
    assert_eq!(
        ss.env.get(ENV_TARGET_FOLDERS).unwrap(),
        &serde_json::to_string(&small).unwrap()
    );
    assert_eq!(
        ss.env.get(ENV_TRACKED_FOLDERS).unwrap(),
        &serde_json::to_string(&small).unwrap()
    );
    assert!(!ss.env.contains_key(ENV_FOLDERS_MANIFEST));

    let os = spec(&m_one);
    assert_eq!(
        os.env.get(ENV_TARGET_FOLDERS).unwrap(),
        &serde_json::to_string(&vec![big[0].clone()]).unwrap()
    );
    assert!(!os.env.contains_key(ENV_TRACKED_FOLDERS));
    assert!(
        os.env
            .values()
            .all(|v| v.len() <= MAX_LAUNCH_FOLDERS_ENV_BYTES)
    );
    let od = read_json(Path::new(os.env.get(ENV_FOLDERS_MANIFEST).unwrap()));
    assert_eq!(
        od["target_folders"],
        serde_json::Value::from(vec![big[0].clone()])
    );
    assert_eq!(od["tracked_folders"], serde_json::Value::from(big.clone()));

    let aspec = spec(&m_all);
    assert!(
        !aspec.env.contains_key(ENV_TARGET_FOLDERS) && !aspec.env.contains_key(ENV_TRACKED_FOLDERS)
    );
    assert!(
        aspec
            .env
            .values()
            .all(|v| v.len() <= MAX_LAUNCH_FOLDERS_ENV_BYTES)
    );
    let mp = PathBuf::from(aspec.env.get(ENV_FOLDERS_MANIFEST).unwrap());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&mp).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    let ad = read_json(&mp);
    assert_eq!(ad["target_folders"], serde_json::Value::from(big.clone()));
    assert_eq!(ad["tracked_folders"], serde_json::Value::from(big));
    live.shutdown().await;
}

#[tokio::test]
async fn set_project_repo_bumps_project_revision_and_emits_live_project_event() {
    let (st, r1d, r2d) = (TestDir::new("rs"), TestDir::new("rr1"), TestDir::new("rr2"));
    let (r1, r2) = (canon(&r1d), canon(&r2d));
    std::fs::create_dir_all(r1.join(".git")).unwrap();
    std::fs::create_dir_all(r2.join(".git")).unwrap();

    let live = Live::start(&st).await;
    live.upsert("proj-rebind", &[]).await;
    let (rev, cursor) = live.proj_rev_cursor("proj-rebind").await;
    assert_eq!(rev, 1);
    let (tx, mut stream) = live
        .sub("watch-rebind", "proj-rebind", "projects", cursor)
        .await;

    for (want, root) in [(2u64, &r1), (3u64, &r2)] {
        live.set_repo("proj-rebind", root).await;
        assert_eq!(live.proj_rev_cursor("proj-rebind").await.0, want);
        let mut saw = false;
        for _ in 0..8 {
            let Some(Ok(f)) = tokio::time::timeout(DEADLINE, stream.next()).await.unwrap() else {
                break;
            };
            if let Some(v1::server_frame::Frame::Delta(d)) = f.frame
                && let Some(v1::Event {
                    change: Some(v1::event::Change::Project(p)),
                    ..
                }) = d.event
            {
                let r = p.r#ref.unwrap();
                assert_eq!((r.id.as_str(), r.revision), ("proj-rebind", want));
                saw = true;
                break;
            }
        }
        assert!(saw, "expected live Change::Project at revision {want}");
    }
    drop(tx);
    live.shutdown().await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn contained_worker_reads_128_folder_manifest_and_blocks_state_dir() {
    let (st, bg) = (TestDir::new("c128s"), TestDir::new("c128d"));
    let deep = canon(&bg).join("x".repeat(80)).join("y".repeat(80));
    std::fs::create_dir_all(&deep).unwrap();
    let big: Vec<String> = (0..128)
        .map(|i| {
            let p = deep.join(format!("repo-{i:03}"));
            std::fs::create_dir(&p).unwrap();
            p.to_str().unwrap().into()
        })
        .collect();
    assert!(serde_json::to_string(&big).unwrap().len() > MAX_LAUNCH_FOLDERS_ENV_BYTES);

    let live = Live::start(&st).await;
    live.upsert("proj-c128", &big).await;
    let mid = live
        .mk_mission("proj-c128", "Contained128", big.clone())
        .await;
    let resolver = WorkspaceResolver::new([])
        .unwrap()
        .with_state_dir(st.path());
    let (agent_id, spec) = live.daemon.read(|s| {
        let agent_id = s.get::<v1::Mission>(&mid).unwrap().root_id.clone();
        let key = SessionKey {
            agent_id: agent_id.clone(),
            harness_key: "claude".into(),
            provider_key: "anthropic".into(),
            account_key: "acct".into(),
        };
        (agent_id, resolver.launch_spec(s, &key).unwrap())
    });

    let manifest = PathBuf::from(spec.env.get(ENV_FOLDERS_MANIFEST).expect("manifest env"));
    let sock_dir = ensure_agent_socket_dir(st.path(), &agent_id).unwrap();
    let state_canon = std::fs::canonicalize(st.path()).unwrap();
    let ledger = state_canon.join(akort_daemon_kernel::storage::DATABASE_FILE);
    assert!(ledger.is_file(), "daemon ledger must exist on host");

    let mut sandbox = WorkerSandboxSpec::new(&agent_id, &spec.cwd, &sock_dir);
    for (name, value) in &spec.env {
        if name == ENV_FOLDERS_MANIFEST {
            sandbox = sandbox.with_ro_state_file(value.clone());
        }
        sandbox = sandbox.with_extra_env(name.clone(), value.clone());
    }
    let policy = ContainmentPolicy::new();
    let args = planned_bwrap_mount_args(&policy, &sandbox).expect("valid manifest sandbox");
    assert!(
        args.windows(3).any(|w| w[0] == "--ro-bind"
            && w[1].as_os_str() == manifest.as_os_str()
            && w[2].as_os_str() == manifest.as_os_str()),
        "expected --ro-bind for manifest {}",
        manifest.display()
    );
    let launch_dir = state_canon.join(LAUNCH_CONTEXT_DIR);
    for arg in &args {
        let p = Path::new(arg);
        assert_ne!(p, state_canon.as_path());
        assert_ne!(p, launch_dir.as_path());
        assert_ne!(p, ledger.as_path());
    }

    let symlink_escape = launch_dir.join("escape-ledger.json");
    std::os::unix::fs::symlink(&ledger, &symlink_escape).unwrap();
    for bad in [ledger.clone(), launch_dir.clone(), symlink_escape] {
        let bad_spec =
            WorkerSandboxSpec::new(&agent_id, &spec.cwd, &sock_dir).with_ro_state_file(&bad);
        assert!(
            matches!(
                planned_bwrap_mount_args(&policy, &bad_spec),
                Err(ContainmentError::InvalidSpec(_))
            ),
            "expected InvalidSpec for {}",
            bad.display()
        );
    }

    let contained = probe_containment_available(&policy);
    if let Err(error) = &contained {
        akort_daemon_kernel::test_support::without_rig(format!("bwrap containment: {error}"));
    }
    if contained.is_ok() {
        let sandbox = sandbox.with_extra_env("AKORT_TEST_LEDGER", ledger.to_string_lossy());
        let script = r#"if [ -e "$AKORT_TEST_LEDGER" ] || [ -r "$AKORT_TEST_LEDGER" ]; then exit 42; fi; exec /bin/cat "$AKORT_FOLDERS_MANIFEST""#;
        let launched = spawn_contained(
            &policy,
            &sandbox,
            "/bin/sh",
            &["-c", script],
            SpawnIo::piped(),
        )
        .expect("spawn contained worker")
        .ready_async()
        .await
        .expect("worker ready");
        let output = tokio::time::timeout(DEADLINE, launched.child.wait_with_output())
            .await
            .expect("worker exit before deadline")
            .expect("collect output");
        assert!(
            output.status.success(),
            "contained worker failed ({:?}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        let body: serde_json::Value =
            serde_json::from_slice(&output.stdout).expect("manifest json from sandbox");
        assert_eq!(body["target_folders"], serde_json::Value::from(big.clone()));
        assert_eq!(body["tracked_folders"], serde_json::Value::from(big));
    }

    live.shutdown().await;
}

#[tokio::test]
async fn filtered_project_listing_and_live_stream_match_non_prefix_substring() {
    let dir = TestDir::new("proj-substr-filter");
    let live = Live::start(&dir).await;
    live.upsert("alpha-needle-one", &[]).await;
    live.upsert("beta-needle-two", &[]).await;
    live.upsert("gamma-other", &[]).await;

    let listed = ProjectService::list_projects(
        &live.svc,
        live.req(v1::ListProjectRecordsRequest {
            window: Some(v1::Window {
                target: Some(local()),
                filter: "needle".into(),
                page: Some(v1::PageRequest {
                    page_size: 50,
                    page_token: String::new(),
                }),
                ..Default::default()
            }),
            archive_filter: None,
        }),
    )
    .await
    .unwrap()
    .into_inner();
    assert_eq!(
        rids(listed.rows, |p| &p.r#ref),
        vec!["alpha-needle-one", "beta-needle-two"]
    );
    let after = listed.at.unwrap().cursor;

    let (tx, mut stream) = live
        .sub_req(v1::SubscribeRequest {
            interest_id: "substr-projects".into(),
            generation: 1,
            target: Some(local()),
            collection: "projects".into(),
            filter: "needle".into(),
            after_cursor: Some(after),
            stream_epoch: Some(live.daemon.stream_epoch().into()),
            ..Default::default()
        })
        .await;
    live.upsert("epsilon-other", &[]).await;
    live.upsert("delta-needle-three", &[]).await;

    let mut seen = Vec::new();
    for _ in 0..8 {
        let Some(Ok(frame)) = tokio::time::timeout(DEADLINE, stream.next()).await.unwrap() else {
            break;
        };
        if let Some(v1::server_frame::Frame::Delta(d)) = frame.frame
            && let Some(v1::Event {
                change: Some(v1::event::Change::Project(p)),
                ..
            }) = d.event
        {
            seen.push(p.r#ref.unwrap().id);
            if seen.iter().any(|id| id == "delta-needle-three") {
                break;
            }
        }
    }
    assert_eq!(seen, vec!["delta-needle-three"]);
    drop(tx);
    live.shutdown().await;
}
