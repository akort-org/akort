//! Round-2 regression tests for project sync ordering, hydration, scoped wildcards, and Windows verbatim paths.

use std::path::{Path, PathBuf};

use akort_client::shadow::atlas::{ENV_LOCAL, MISSION_USAGE, PROJECT_ATLAS, PROJECT_BEACON};
use akort_client::{
    AkortStore, BackendMode, ClientError, Collection, ConnectionState, GrpcAuth, InterestPhase,
    InterestSpec, ScenarioInput, connect_with_auth, v1,
};
use tokio::sync::mpsc;
use tokio_stream::{StreamExt, wrappers::ReceiverStream};

use crate::common::{
    DEVICE, HookedClient, LiveDaemon, ProjectListMode, live_env, meta, phase, project_id as pid,
    project_row, scope, shadow, strip_windows_verbatim, target, until, within,
};

#[tokio::test]
async fn overlapping_interests_drop_stale_project_upsert_and_stale_delete() {
    let (base, _) = shadow();
    let hooked = HookedClient::wrap(base, true);
    let store = AkortStore::new(hooked.clone(), scope());
    store.open_environment_interest();
    store.open_interest(InterestSpec {
        interest_id: "watch-beacon".into(),
        collection: Collection::Projects,
        target: v1::Target {
            project_id: Some(PROJECT_BEACON.into()),
            ..target()
        },
        filter: String::new(),
        page_size: 50,
    });
    store.start();
    until(&store, |s| {
        live_env(s)
            && s.interest("watch-beacon")
                .is_some_and(|i| i.phase == InterestPhase::Live && i.applied_cursor.is_some())
    })
    .await;

    let del = v1::Ref {
        environment_id: ENV_LOCAL.into(),
        kind: "projects".into(),
        id: PROJECT_BEACON.into(),
        revision: 2,
    };
    hooked
        .push_delta("environment", 20, v1::event::Change::Deleted(del.clone()))
        .await;
    until(&store, |s| !s.projects.contains_key(PROJECT_BEACON)).await;

    hooked
        .push_delta(
            "watch-beacon",
            15,
            v1::event::Change::Project(project_row(PROJECT_BEACON, 2, "Stale Beacon")),
        )
        .await;
    hooked
        .push_delta(
            "environment",
            21,
            v1::event::Change::Project(project_row(PROJECT_ATLAS, 8, "Atlas Check")),
        )
        .await;
    let s1 = until(&store, |s| {
        s.projects
            .get(PROJECT_ATLAS)
            .is_some_and(|p| p.name == "Atlas Check")
    })
    .await;
    assert!(!s1.projects.contains_key(PROJECT_BEACON));

    hooked
        .push_delta(
            "environment",
            30,
            v1::event::Change::Project(project_row(PROJECT_BEACON, 1, "Recreated Beacon")),
        )
        .await;
    until(&store, |s| {
        s.projects
            .get(PROJECT_BEACON)
            .is_some_and(|p| p.name == "Recreated Beacon")
    })
    .await;
    hooked
        .push_delta("watch-beacon", 20, v1::event::Change::Deleted(del))
        .await;
    hooked
        .push_delta(
            "environment",
            31,
            v1::event::Change::Project(project_row(PROJECT_ATLAS, 9, "Atlas Sentinel")),
        )
        .await;
    let s2 = until(&store, |s| {
        s.projects
            .get(PROJECT_ATLAS)
            .is_some_and(|p| p.name == "Atlas Sentinel")
    })
    .await;
    assert_eq!(
        s2.projects.get(PROJECT_BEACON).map(|p| p.name.as_str()),
        Some("Recreated Beacon")
    );
    store.close();
}

#[tokio::test]
async fn delayed_get_project_after_delete_and_refresh_does_not_resurrect() {
    let (base, controls) = shadow();
    let hooked = HookedClient::wrap(base, false);
    let store = AkortStore::new(hooked.clone(), scope());
    store.open_environment_interest();
    store.start();
    until(&store, |s| {
        live_env(s) && s.projects.contains_key(PROJECT_BEACON)
    })
    .await;

    let (entered, release) = hooked.pause_next_get_project();
    let gs = store.clone();
    let task = tokio::spawn(async move { gs.get_project(PROJECT_BEACON).await });
    within(entered).await.unwrap();

    assert!(controls.delete_project(PROJECT_BEACON));
    until(&store, |s| !s.projects.contains_key(PROJECT_BEACON)).await;

    let listed = store.refresh_projects().await.unwrap();
    assert!(!listed.rows.iter().any(|p| pid(p) == PROJECT_BEACON));

    release.send(()).unwrap();
    assert!(within(task).await.unwrap().unwrap().project.is_some());
    assert!(!store.snapshot().projects.contains_key(PROJECT_BEACON));
    store.close();
}

#[tokio::test]
async fn projects_hydrated_tracks_authoritative_project_service() {
    let (base, _) = shadow();
    let unserved = HookedClient::wrap(base, false);
    *unserved.list_mode.lock() = ProjectListMode::Incompatible;
    let unserved_store = AkortStore::new(unserved, scope());
    unserved_store.open_environment_interest();
    unserved_store.start();
    let failed = until(&unserved_store, |s| {
        s.interest("environment")
            .is_some_and(|i| matches!(i.phase, InterestPhase::Failed(_)))
    })
    .await;
    assert_eq!(failed.connection, ConnectionState::Live);
    assert!(!failed.projects_hydrated && failed.missions.is_empty());
    assert!(matches!(
        unserved_store.refresh_projects().await,
        Err(ClientError::IncompatibleProtocol(_))
    ));
    assert!(!unserved_store.snapshot().projects_hydrated);
    unserved_store.close();

    let (base2, _) = shadow();
    let empty = HookedClient::wrap(base2, false);
    *empty.list_mode.lock() = ProjectListMode::Empty;
    let empty_store = AkortStore::new(empty, scope());
    empty_store.open_environment_interest();
    empty_store.start();
    let live_empty = until(&empty_store, live_env).await;
    assert!(live_empty.projects_hydrated && live_empty.projects.is_empty());
    empty_store.close();
}

async fn run_wildcard_scope_check(use_grpc: bool) -> (Vec<String>, Vec<String>, bool) {
    let live = if use_grpc {
        Some(LiveDaemon::start_atlas().await)
    } else {
        None
    };
    let mode = live.as_ref().map_or(BackendMode::Shadow, |l| {
        BackendMode::parse(&l.endpoint).unwrap()
    });
    let tok = live.as_ref().map_or("", |l| l.daemon.owner_session_token());
    let conn = connect_with_auth(mode, Some(GrpcAuth::owner(DEVICE, tok)))
        .await
        .unwrap();
    let store = AkortStore::new(conn.client.clone(), scope());
    store.open_interest(InterestSpec {
        interest_id: "scoped-beacon".into(),
        collection: Collection::All,
        target: v1::Target {
            project_id: Some(PROJECT_BEACON.into()),
            ..target()
        },
        filter: String::new(),
        page_size: 200,
    });
    store.start();
    let snap = until(&store, |s| {
        s.interest("scoped-beacon")
            .is_some_and(|i| i.phase == InterestPhase::Live && i.applied_cursor.is_some())
    })
    .await;
    let projects: Vec<String> = snap.projects.keys().cloned().collect();
    let missions: Vec<String> = snap.missions.keys().cloned().collect();
    let leaked = snap
        .missions
        .values()
        .any(|m| m.project_id != PROJECT_BEACON)
        || !snap.waves.is_empty()
        || !snap.requests.is_empty()
        || !snap.plan_nodes.is_empty()
        || !snap.plan_edges.is_empty()
        || !snap.findings.is_empty()
        || !snap.prs.is_empty()
        || !snap.environments.is_empty()
        || !snap.accounts.is_empty();
    store.close();
    drop(live);
    (projects, missions, leaked)
}

#[tokio::test]
async fn project_scoped_wildcard_hydrates_only_target_project_parity() {
    let (s, g) = (
        run_wildcard_scope_check(false).await,
        run_wildcard_scope_check(true).await,
    );
    assert_eq!(s, g);
    assert_eq!(s.0, vec![PROJECT_BEACON]);
    assert_eq!(s.1, vec![MISSION_USAGE]);
    assert!(!s.2);
}

#[tokio::test]
async fn shadow_import_commit_emits_mission_before_children_with_project_scope() {
    let (client, controls) = shadow();
    let entry = serde_json::json!({
        "source_path": "/imports/claude/thread-1.jsonl", "item_kind": "thread",
        "title": "Imported Atlas Thread", "project_key": PROJECT_ATLAS,
        "turns": [{"assistant": false, "text": "hello imported"}]
    })
    .to_string();
    controls
        .inject(ScenarioInput::SeedImportSource {
            kind: "claude_code".into(),
            path: "/imports/claude".into(),
            fingerprint: "fp-import-1".into(),
            title: "Claude".into(),
            item_ids: vec![entry],
        })
        .await
        .unwrap();
    let preview = client
        .preview_import(v1::PreviewImportRequest {
            meta: meta(target(), 0),
            source_ref: Some(v1::Ref {
                environment_id: ENV_LOCAL.into(),
                kind: "claude_code".into(),
                id: "/imports/claude".into(),
                revision: 0,
            }),
        })
        .await
        .unwrap();
    let mref = preview.result.clone().unwrap();
    let staged = client
        .stage_import(v1::StageImportRequest {
            meta: meta(target(), preview.revision),
            manifest_ref: Some(mref.clone()),
            duplicate_policy: Some(v1::DuplicatePolicy::Skip as i32),
            selected_item_ids: Vec::new(),
        })
        .await
        .unwrap();
    let at = controls.head();
    let (tx, rx) = mpsc::channel(8);
    let mut stream = client.sync_events(ReceiverStream::new(rx)).await.unwrap();
    tx.send(v1::ClientFrame {
        frame: Some(v1::client_frame::Frame::Subscribe(v1::SubscribeRequest {
            interest_id: "atlas-import".into(),
            generation: 1,
            target: Some(v1::Target {
                project_id: Some(PROJECT_ATLAS.into()),
                ..target()
            }),
            collection: "*".into(),
            after_cursor: Some(at.cursor),
            stream_epoch: Some(at.stream_epoch),
            ..Default::default()
        })),
    })
    .await
    .unwrap();
    assert!(matches!(
        within(stream.next()).await.unwrap().unwrap().frame,
        Some(v1::server_frame::Frame::Ready(_))
    ));
    let committed = client
        .commit_import(v1::CommitImportRequest {
            meta: meta(target(), staged.revision),
            manifest_ref: Some(mref),
        })
        .await
        .unwrap();
    assert_eq!(phase(&committed), v1::ReceiptPhase::Completed);

    let mut order = Vec::new();
    for _ in 0..8 {
        let Some(Ok(frame)) = within(stream.next()).await else {
            break;
        };
        if let Some(v1::server_frame::Frame::Delta(d)) = frame.frame
            && let Some(ev) = d.event
            && let Some(change) = ev.change
        {
            match change {
                v1::event::Change::Mission(_) => order.push("mission"),
                v1::event::Change::Agent(_) => order.push("agent"),
                v1::event::Change::TranscriptItem(_) => order.push("transcript"),
                _ => {}
            }
            if order.len() == 3 {
                break;
            }
        }
    }
    assert_eq!(order, vec!["mission", "agent", "transcript"]);
}

#[test]
fn strip_windows_verbatim_normalizes_drive_prefix_only() {
    assert_eq!(
        strip_windows_verbatim(Path::new(r"\\?\C:\Users\dev\repo")),
        PathBuf::from(r"C:\Users\dev\repo")
    );
    assert_eq!(
        strip_windows_verbatim(Path::new(r"\\?\UNC\server\share")),
        PathBuf::from(r"\\?\UNC\server\share")
    );
    assert_eq!(
        strip_windows_verbatim(Path::new("/tmp/repo")),
        PathBuf::from("/tmp/repo")
    );
}

struct TempRepoDir(PathBuf);

impl TempRepoDir {
    fn new(label: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "akort-client-{label}-{}",
            akort_proto::new_request_id()
        ));
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        let canon = strip_windows_verbatim(&std::fs::canonicalize(&dir).unwrap());
        Self(canon)
    }
}

impl Drop for TempRepoDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn run_rebind_parity(use_grpc: bool) -> Vec<(u64, u64)> {
    let r1 = TempRepoDir::new("rebind-r1");
    let r2 = TempRepoDir::new("rebind-r2");
    let live = if use_grpc {
        Some(LiveDaemon::start_atlas().await)
    } else {
        None
    };
    let mode = live.as_ref().map_or(BackendMode::Shadow, |l| {
        BackendMode::parse(&l.endpoint).unwrap()
    });
    let tok = live.as_ref().map_or("", |l| l.daemon.owner_session_token());
    let conn = connect_with_auth(mode, Some(GrpcAuth::owner(DEVICE, tok)))
        .await
        .unwrap();
    let client = conn.client;
    let project_id = "proj-rebind-parity";
    let pt = v1::Target {
        project_id: Some(project_id.into()),
        ..target()
    };
    let created = client
        .upsert_project(v1::UpsertProjectRequest {
            meta: meta(pt.clone(), 0),
            name: "Rebind Parity".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(phase(&created), v1::ReceiptPhase::Completed);

    let initial = client
        .get_project(v1::GetProjectRequest {
            target: Some(pt.clone()),
        })
        .await
        .unwrap();
    let init_proj = initial.project.unwrap();
    assert!(init_proj.workspace_ref.is_none());
    let init_rev = init_proj.r#ref.unwrap().revision;
    assert_eq!(init_rev, 1);
    let at = initial.at.unwrap();

    let (tx, rx) = mpsc::channel(8);
    let mut stream = client.sync_events(ReceiverStream::new(rx)).await.unwrap();
    tx.send(v1::ClientFrame {
        frame: Some(v1::client_frame::Frame::Subscribe(v1::SubscribeRequest {
            interest_id: "watch-rebind-parity".into(),
            generation: 1,
            target: Some(pt.clone()),
            collection: "projects".into(),
            after_cursor: Some(at.cursor),
            stream_epoch: Some(at.stream_epoch),
            ..Default::default()
        })),
    })
    .await
    .unwrap();
    assert!(matches!(
        within(stream.next()).await.unwrap().unwrap().frame,
        Some(v1::server_frame::Frame::Ready(_))
    ));

    let mut observed = Vec::new();
    for root in [&r1.0, &r2.0] {
        let receipt = client
            .set_project_repo(v1::SetProjectRepoRequest {
                meta: meta(target(), 0),
                project_id: project_id.into(),
                repo_root: root.to_str().unwrap().into(),
            })
            .await
            .unwrap();
        assert_eq!(phase(&receipt), v1::ReceiptPhase::Completed);
        let got_rev = client
            .get_project(v1::GetProjectRequest {
                target: Some(pt.clone()),
            })
            .await
            .unwrap()
            .project
            .unwrap()
            .r#ref
            .unwrap()
            .revision;
        let mut live_rev = None;
        for _ in 0..8 {
            let Some(Ok(frame)) = within(stream.next()).await else {
                break;
            };
            if let Some(v1::server_frame::Frame::Delta(d)) = frame.frame
                && let Some(v1::Event {
                    change: Some(v1::event::Change::Project(p)),
                    ..
                }) = d.event
            {
                let r = p.r#ref.unwrap();
                assert_eq!(r.id, project_id);
                live_rev = Some(r.revision);
                break;
            }
        }
        observed.push((got_rev, live_rev.expect("live Change::Project")));
    }
    drop(tx);
    drop(live);
    observed
}

#[tokio::test]
async fn set_project_repo_rebind_bumps_revision_and_emits_project_event_parity() {
    let shadow_obs = run_rebind_parity(false).await;
    let grpc_obs = run_rebind_parity(true).await;
    assert_eq!(shadow_obs, vec![(2, 2), (3, 3)]);
    assert_eq!(shadow_obs, grpc_obs);
}
