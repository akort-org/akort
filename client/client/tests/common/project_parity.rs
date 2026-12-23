use std::sync::Arc;

use akort_client::{
    AkortClient, AkortStore, BackendMode, ClientError, Collection, GrpcAuth, InterestPhase,
    InterestSpec, ShadowBackend, connect_with_auth, v1,
};
use akort_daemon::fixture::ids::{DEVICE_PHONE, DEVICE_PHONE_CREDENTIAL};
use tokio_stream::StreamExt;

use super::{
    DEVICE, LiveDaemon, TempDir, issue_code, meta, phase, project_icon as icon, project_id as pid,
    scope, target, tracked_folder as folder, until, within,
};
#[cfg(not(unix))]
use v1::IssueCode::InvalidArgument;
use v1::ReceiptPhase::Completed;
#[cfg(not(unix))]
use v1::ReceiptPhase::Rejected;

pub type Rej = (v1::ReceiptPhase, Option<v1::IssueCode>);

fn rej(r: &v1::Receipt) -> Rej {
    (phase(r), issue_code(r))
}

async fn mk_mission(store: &AkortStore, id: &str, goal: &str, fs: Vec<String>) -> v1::Receipt {
    store
        .create_mission_with_folders(
            id,
            goal,
            Some(goal.into()),
            v1::RuntimeMode::FullAccess,
            v1::InteractionMode::Default,
            v1::WorktreePolicy::IsolatedPerLane,
            None,
            fs,
        )
        .await
        .unwrap()
}

#[derive(Debug, PartialEq)]
pub struct ScopeParityReport {
    pub records_a: Vec<String>,
    pub legacy_a: Vec<String>,
    pub hydrated_a_only: Vec<String>,
    pub hydrated_a_and_b: Vec<String>,
    pub stream_saw_a_mission_agent_transcript: (bool, bool, bool),
    pub stream_saw_b_leak: bool,
}

pub async fn run_scope_parity_scenario(use_grpc: bool) -> ScopeParityReport {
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
    let client = conn.client.clone();

    for (id, name) in [("proj-scope-a", "Scope A"), ("proj-scope-b", "Scope B")] {
        let r = client
            .upsert_project(v1::UpsertProjectRequest {
                meta: meta(
                    v1::Target {
                        project_id: Some(id.into()),
                        ..target()
                    },
                    0,
                ),
                name: name.into(),
                workspace_ref: None,
                settings: None,
            })
            .await
            .unwrap();
        assert_eq!(phase(&r), Completed);
    }

    let win_a = v1::Window {
        target: Some(v1::Target {
            project_id: Some("proj-scope-a".into()),
            ..target()
        }),
        ..Default::default()
    };
    let records_a: Vec<String> = client
        .list_project_records(v1::ListProjectRecordsRequest {
            window: Some(win_a.clone()),
            archive_filter: None,
        })
        .await
        .unwrap()
        .rows
        .iter()
        .map(|p| pid(p).to_owned())
        .collect();
    let legacy_a: Vec<String> = client
        .list_projects(v1::ListProjectsRequest {
            window: Some(win_a),
        })
        .await
        .unwrap()
        .rows
        .iter()
        .map(|p| pid(p).to_owned())
        .collect();

    let store = AkortStore::new(client.clone(), scope());
    store.open_interest(InterestSpec {
        interest_id: "proj-a-only".into(),
        collection: Collection::Projects,
        target: v1::Target {
            project_id: Some("proj-scope-a".into()),
            ..target()
        },
        filter: String::new(),
        page_size: 50,
    });
    store.start();
    let snap_a = until(&store, |s| {
        s.interest("proj-a-only")
            .is_some_and(|i| i.phase == InterestPhase::Live && i.applied_cursor.is_some())
    })
    .await;
    let hydrated_a_only: Vec<String> = snap_a.projects.keys().cloned().collect();

    store.open_interest(InterestSpec {
        interest_id: "proj-b-only".into(),
        collection: Collection::Projects,
        target: v1::Target {
            project_id: Some("proj-scope-b".into()),
            ..target()
        },
        filter: String::new(),
        page_size: 50,
    });
    let snap_ab = until(&store, |s| {
        s.interest("proj-b-only")
            .is_some_and(|i| i.phase == InterestPhase::Live && i.applied_cursor.is_some())
    })
    .await;
    let hydrated_a_and_b: Vec<String> = snap_ab.projects.keys().cloned().collect();

    let at = client
        .get_project(v1::GetProjectRequest {
            target: Some(v1::Target {
                project_id: Some("proj-scope-a".into()),
                ..target()
            }),
        })
        .await
        .unwrap()
        .at
        .unwrap();
    let (tx, rx) = tokio::sync::mpsc::channel(8);
    let mut stream = client
        .sync_events(tokio_stream::wrappers::ReceiverStream::new(rx))
        .await
        .unwrap();
    tx.send(v1::ClientFrame {
        frame: Some(v1::client_frame::Frame::Subscribe(v1::SubscribeRequest {
            interest_id: "watch-scope-a".into(),
            generation: 1,
            target: Some(v1::Target {
                project_id: Some("proj-scope-a".into()),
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

    let m_b = mk_mission(&store, "proj-scope-b", "B work", vec![]).await;
    let m_a = mk_mission(&store, "proj-scope-a", "A work", vec![]).await;
    assert_eq!((phase(&m_b), phase(&m_a)), (Completed, Completed));
    let (m_b_id, m_a_id) = (m_b.result.unwrap().id, m_a.result.unwrap().id);
    let missions = client
        .list_missions(v1::ListMissionsRequest { window: None })
        .await
        .unwrap()
        .rows;
    let root_of = |mid: &str| {
        missions
            .iter()
            .find(|m| m.r#ref.as_ref().is_some_and(|r| r.id == mid))
            .unwrap()
            .root_id
            .clone()
    };
    let (root_b, root_a) = (root_of(&m_b_id), root_of(&m_a_id));

    let (mut saw_m, mut saw_a, mut saw_t, mut saw_b_leak) = (false, false, false, false);
    for _ in 0..24 {
        let Some(Ok(frame)) = within(stream.next()).await else {
            break;
        };
        if let Some(v1::server_frame::Frame::Delta(d)) = frame.frame
            && let Some(ev) = d.event
            && let Some(change) = ev.change
        {
            match change {
                v1::event::Change::Mission(m) => {
                    if m.project_id == "proj-scope-a" {
                        saw_m = true;
                    } else {
                        saw_b_leak = true;
                    }
                }
                v1::event::Change::Agent(a) => {
                    let aid = a.r#ref.map_or_default(|r| r.id);
                    if aid == root_a {
                        saw_a = true;
                    } else if aid == root_b {
                        saw_b_leak = true;
                    }
                }
                v1::event::Change::TranscriptItem(t) => {
                    if t.thread_id == format!("thread-{root_a}") {
                        saw_t = true;
                    } else if t.thread_id == format!("thread-{root_b}") {
                        saw_b_leak = true;
                    }
                }
                _ => {}
            }
            if saw_m && saw_a && saw_t {
                break;
            }
        }
    }
    drop(tx);
    store.close();
    drop(live);

    ScopeParityReport {
        records_a,
        legacy_a,
        hydrated_a_only,
        hydrated_a_and_b,
        stream_saw_a_mission_agent_transcript: (saw_m, saw_a, saw_t),
        stream_saw_b_leak: saw_b_leak,
    }
}

#[derive(Debug, PartialEq)]
pub struct SecurityParityReport {
    pub phone_denied: (bool, bool, bool, bool),
    pub phone_metadata_ok: bool,
    pub tracked_folder_preserved: bool,
    pub admission_rejects: (Rej, Rej, Rej, Rej),
    pub legacy_dir_favicon_found: bool,
    pub legacy_dir_mission_rejected: Rej,
    pub id_collision_safe: bool,
}

pub async fn run_security_parity_scenario(use_grpc: bool) -> SecurityParityReport {
    let live = if use_grpc {
        Some(LiveDaemon::start_atlas().await)
    } else {
        None
    };
    let (owner, phone): (Arc<dyn AkortClient>, Arc<dyn AkortClient>) = match &live {
        Some(live) => {
            let mode = BackendMode::parse(&live.endpoint).unwrap();
            let o = connect_with_auth(
                mode.clone(),
                Some(GrpcAuth::owner(DEVICE, live.daemon.owner_session_token())),
            )
            .await
            .unwrap()
            .client;
            let p = connect_with_auth(
                mode,
                Some(GrpcAuth::new("", DEVICE_PHONE, DEVICE_PHONE_CREDENTIAL)),
            )
            .await
            .unwrap()
            .client;
            (o, p)
        }
        None => {
            let (base, _) = ShadowBackend::atlas();
            (
                Arc::new(base.clone().with_device_id(DEVICE)),
                Arc::new(base.with_device_id(DEVICE_PHONE)),
            )
        }
    };

    let (work, outside) = (TempDir::new("sec-work"), TempDir::new("sec-outside"));
    let (repo_a, repo_b) = (work.0.join("repo-a"), work.0.join("repo-b"));
    std::fs::create_dir(&repo_a).unwrap();
    std::fs::create_dir(&repo_b).unwrap();
    std::fs::write(repo_b.join("favicon.svg"), b"<svg>secret</svg>").unwrap();
    let file_path = work.0.join("not-a-dir.txt");
    std::fs::write(&file_path, b"hi").unwrap();
    let (a_s, b_s) = (
        repo_a.to_str().unwrap().to_owned(),
        repo_b.to_str().unwrap().to_owned(),
    );

    let owner_meta = |pid: Option<&str>, rev: u64| {
        meta(
            v1::Target {
                project_id: pid.map(str::to_owned),
                ..target()
            },
            rev,
        )
    };
    let phone_meta = |pid: Option<&str>, rev: u64| {
        let mut m = owner_meta(pid, rev).unwrap();
        m.device_id = DEVICE_PHONE.to_owned();
        Some(m)
    };

    let created = owner
        .upsert_project(v1::UpsertProjectRequest {
            meta: owner_meta(Some("proj-owned"), 0),
            name: "Owned".into(),
            workspace_ref: None,
            settings: Some(v1::ProjectSettings {
                tracked_folders: vec![folder(a_s.clone(), "")],
                ..Default::default()
            }),
        })
        .await
        .unwrap();
    assert_eq!(phase(&created), Completed);

    let is_unauth =
        |res: Result<v1::Receipt, ClientError>| matches!(res, Err(ClientError::Unauthorized(_)));
    let d1 = is_unauth(
        phone
            .upsert_project(v1::UpsertProjectRequest {
                meta: phone_meta(Some("proj-owned"), created.revision),
                name: "Wipe".into(),
                workspace_ref: None,
                settings: Some(Default::default()),
            })
            .await,
    );
    let d2 = is_unauth(
        phone
            .upsert_project(v1::UpsertProjectRequest {
                meta: phone_meta(Some("proj-owned"), created.revision),
                name: "Ws".into(),
                workspace_ref: Some(v1::Ref {
                    kind: "workspaces".into(),
                    id: "ws-1".into(),
                    ..Default::default()
                }),
                settings: None,
            })
            .await,
    );
    let d3 = is_unauth(
        phone
            .update_project(v1::UpdateProjectRequest {
                meta: phone_meta(Some("proj-owned"), created.revision),
                set_tracked_folders: true,
                ..Default::default()
            })
            .await,
    );
    let d4 = is_unauth(
        phone
            .update_project(v1::UpdateProjectRequest {
                meta: phone_meta(Some("proj-owned"), created.revision),
                set_tracked_folders: false,
                tracked_folders: vec![folder(b_s.clone(), "")],
                ..Default::default()
            })
            .await,
    );
    let ok_edit = phone
        .update_project(v1::UpdateProjectRequest {
            meta: phone_meta(Some("proj-owned"), created.revision),
            archived: Some(true),
            set_icon: true,
            icon: Some(icon(0, "star", "amber")),
            ..Default::default()
        })
        .await
        .unwrap();
    let kept = owner
        .get_project(v1::GetProjectRequest {
            target: Some(v1::Target {
                project_id: Some("proj-owned".into()),
                ..target()
            }),
        })
        .await
        .unwrap()
        .project
        .unwrap()
        .settings
        .unwrap();

    let try_admit = |id: &str, fs: Vec<v1::TrackedFolder>| {
        let owner = owner.clone();
        let req = v1::UpsertProjectRequest {
            meta: owner_meta(Some(id), 0),
            name: "Bad".into(),
            workspace_ref: None,
            settings: Some(v1::ProjectSettings {
                tracked_folders: fs,
                ..Default::default()
            }),
        };
        async move { rej(&owner.upsert_project(req).await.unwrap()) }
    };
    let rej_missing = try_admit(
        "proj-miss",
        vec![folder(work.0.join("does-not-exist").to_str().unwrap(), "")],
    )
    .await;
    let rej_file = try_admit("proj-file", vec![folder(file_path.to_str().unwrap(), "")]).await;
    let rej_dup = try_admit(
        "proj-dup",
        vec![folder(a_s.clone(), ""), folder(format!("{a_s}/"), "")],
    )
    .await;
    #[cfg(unix)]
    let rej_sym = {
        let sym = work.0.join("sym-dir");
        std::os::unix::fs::symlink(&outside.0, &sym).unwrap();
        try_admit("proj-sym", vec![folder(sym.to_str().unwrap(), "")]).await
    };
    #[cfg(not(unix))]
    let rej_sym = (Rejected, Some(InvalidArgument));

    let pinned_icon = Some(icon(1, "🔥", "orange"));
    for n in 1..=8 {
        let id = format!("project-{n:06}");
        let r = owner
            .upsert_project(v1::UpsertProjectRequest {
                meta: owner_meta(Some(&id), 0),
                name: format!("Pinned {n}"),
                workspace_ref: None,
                settings: Some(v1::ProjectSettings {
                    icon: pinned_icon.clone(),
                    ..Default::default()
                }),
            })
            .await
            .unwrap();
        assert_eq!(phase(&r), Completed);
    }

    let legacy = phone
        .create_project(v1::CreateProjectRequest {
            meta: phone_meta(None, 0),
            workspace_ref: Some(v1::Ref {
                kind: "dir_binding".into(),
                id: b_s.clone(),
                ..Default::default()
            }),
        })
        .await
        .unwrap();
    assert_eq!(phase(&legacy), Completed);
    let legacy_pid = legacy.result.unwrap().id;
    let legacy_dir_favicon_found = phone
        .get_project_favicon(v1::GetProjectFaviconRequest {
            target: Some(v1::Target {
                project_id: Some(legacy_pid.clone()),
                ..target()
            }),
        })
        .await
        .unwrap()
        .found;
    let legacy_dir_mission_rejected = rej(&owner
        .create_mission(v1::CreateMissionRequest {
            meta: owner_meta(Some(&legacy_pid), 0),
            goal: "Unadmitted".into(),
            target_folders: vec![b_s],
            runtime_mode: Some(v1::RuntimeMode::FullAccess as i32),
            interaction_mode: Some(v1::InteractionMode::Default as i32),
            worktree_policy: Some(v1::WorktreePolicy::IsolatedPerLane as i32),
            ..Default::default()
        })
        .await
        .unwrap());

    let auto_up = owner
        .upsert_project(v1::UpsertProjectRequest {
            meta: owner_meta(None, 0),
            name: "Auto Up".into(),
            workspace_ref: None,
            settings: None,
        })
        .await
        .unwrap();
    let auto_cp = owner
        .create_project(v1::CreateProjectRequest {
            meta: owner_meta(None, 0),
            workspace_ref: Some(v1::Ref {
                kind: "workspaces".into(),
                id: "ws-auto".into(),
                ..Default::default()
            }),
        })
        .await
        .unwrap();
    assert_eq!((phase(&auto_up), phase(&auto_cp)), (Completed, Completed));
    let (u_id, c_id) = (auto_up.result.unwrap().id, auto_cp.result.unwrap().id);
    let mut intact = u_id != c_id
        && u_id != legacy_pid
        && c_id != legacy_pid
        && !u_id.is_empty()
        && !c_id.is_empty();
    for n in 1..=8 {
        let id = format!("project-{n:06}");
        let p = owner
            .get_project(v1::GetProjectRequest {
                target: Some(v1::Target {
                    project_id: Some(id.clone()),
                    ..target()
                }),
            })
            .await
            .unwrap()
            .project
            .unwrap();
        if u_id == id
            || c_id == id
            || legacy_pid == id
            || p.name != format!("Pinned {n}")
            || p.settings.unwrap().icon != pinned_icon
        {
            intact = false;
        }
    }
    drop(live);

    SecurityParityReport {
        phone_denied: (d1, d2, d3, d4),
        phone_metadata_ok: phase(&ok_edit) == Completed,
        tracked_folder_preserved: kept.archived
            && kept.tracked_folders.len() == 1
            && kept.tracked_folders[0].path == a_s,
        admission_rejects: (rej_missing, rej_file, rej_dup, rej_sym),
        legacy_dir_favicon_found,
        legacy_dir_mission_rejected,
        id_collision_safe: intact,
    }
}
