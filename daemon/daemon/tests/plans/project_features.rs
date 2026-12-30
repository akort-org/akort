// SPDX-License-Identifier: AGPL-3.0-only
//! End-to-end tests for ProjectService: icons, colors, favicon jail, archive filter, multirepo, authz, and SyncEvents.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use crate::common;
use akort_client::v1;
use akort_daemon_kernel::session::SessionKey;
use akort_daemon_mcp::mcp::{McpTokenAuthority, MintTokenSpec};
use akort_daemon_runtime::daemon::AkortDaemon;
use akort_daemon_runtime::fixture::ids;
use akort_daemon_workspace::harness::workspace::{
    ENV_TARGET_FOLDERS, ENV_TRACKED_FOLDERS, LaunchSpecSource, WorkspaceError, WorkspaceResolver,
};
use akort_proto::{MAX_FAVICON_BYTES, PROJECT_COLORS};
use akort_rpc::v1::event_stream_service_client::EventStreamServiceClient;
use akort_rpc::v1::mission_service_client::MissionServiceClient;
use akort_rpc::v1::project_service_client::ProjectServiceClient;
use common::*;
use sha2::{Digest, Sha256};
use tokio_stream::StreamExt;
use tonic::Code;
use tonic::service::interceptor::InterceptedService;
use tonic::transport::Channel;

const DEADLINE: Duration = Duration::from_secs(15);
type ProjectClient = ProjectServiceClient<InterceptedService<Channel, Caller>>;
type MissionClient = MissionServiceClient<InterceptedService<Channel, Caller>>;

#[derive(Clone)]
struct Caller(Option<String>, String, String);

impl tonic::service::Interceptor for Caller {
    fn call(&mut self, mut req: tonic::Request<()>) -> Result<tonic::Request<()>, tonic::Status> {
        let md = req.metadata_mut();
        if let Some(a) = &self.0 {
            md.insert(
                akort_daemon_runtime::server::ACTOR_HEADER,
                a.parse().unwrap(),
            );
        }
        md.insert(
            akort_daemon_runtime::server::DEVICE_HEADER,
            self.1.parse().unwrap(),
        );
        md.insert(
            akort_daemon_runtime::server::CREDENTIAL_HEADER,
            self.2.parse().unwrap(),
        );
        Ok(req)
    }
}

struct Live {
    daemon: Arc<AkortDaemon>,
    ch: Channel,
    stop: tokio::sync::oneshot::Sender<()>,
    server: tokio::task::JoinHandle<Result<(), akort_daemon_kernel::error::DaemonError>>,
}

impl Live {
    async fn start(daemon: Arc<AkortDaemon>) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (stop, rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(akort_daemon_runtime::server::serve_with_shutdown(
            listener,
            daemon.clone(),
            async {
                let _ = rx.await;
            },
        ));
        let ch = tonic::transport::Endpoint::from_shared(url)
            .unwrap()
            .connect()
            .await
            .unwrap();
        Self {
            daemon,
            ch,
            stop,
            server,
        }
    }

    fn owner(&self) -> Caller {
        Caller(
            Some("owner".into()),
            "desktop-local".into(),
            self.daemon.owner_session_token().into(),
        )
    }
    fn phone() -> Caller {
        Caller(
            None,
            ids::DEVICE_PHONE.into(),
            ids::DEVICE_PHONE_CREDENTIAL.into(),
        )
    }
    fn projects(&self, c: &Caller) -> ProjectClient {
        ProjectServiceClient::with_interceptor(self.ch.clone(), c.clone())
    }
    fn missions(&self, c: &Caller) -> MissionClient {
        MissionServiceClient::with_interceptor(self.ch.clone(), c.clone())
    }
    fn events(&self, c: &Caller) -> EventStreamServiceClient<InterceptedService<Channel, Caller>> {
        EventStreamServiceClient::with_interceptor(self.ch.clone(), c.clone())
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
fn workdir(prefix: &str) -> (TestDir, PathBuf) {
    let d = TestDir::new(prefix);
    let p = akort_daemon_kernel::fsutil::strip_windows_verbatim(
        &std::fs::canonicalize(d.path()).unwrap(),
    );
    (d, p)
}
fn icon(kind: v1::project_icon::Kind) -> v1::ProjectIcon {
    v1::ProjectIcon { kind: Some(kind) }
}
fn lucide(n: &str, c: &str) -> v1::ProjectIcon {
    icon(v1::project_icon::Kind::Lucide(v1::ProjectIconLucide {
        name: n.into(),
        color: c.into(),
    }))
}
fn emoji(e: &str, c: &str) -> v1::ProjectIcon {
    icon(v1::project_icon::Kind::Emoji(v1::ProjectIconEmoji {
        emoji: e.into(),
        color: c.into(),
    }))
}
fn mono(t: &str, c: &str) -> v1::ProjectIcon {
    icon(v1::project_icon::Kind::Monogram(v1::ProjectIconMonogram {
        text: t.into(),
        color: c.into(),
    }))
}
fn tf(p: impl Into<String>) -> v1::TrackedFolder {
    v1::TrackedFolder {
        path: p.into(),
        name: String::new(),
    }
}
fn folders(tracked_folders: Vec<v1::TrackedFolder>) -> Option<v1::ProjectSettings> {
    Some(v1::ProjectSettings {
        tracked_folders,
        ..Default::default()
    })
}

async fn upsert(
    c: &mut ProjectClient,
    id: &str,
    name: &str,
    settings: Option<v1::ProjectSettings>,
) -> v1::Receipt {
    c.upsert_project(v1::UpsertProjectRequest {
        meta: meta(pt(id), 0),
        name: name.into(),
        workspace_ref: None,
        settings,
    })
    .await
    .unwrap()
    .into_inner()
}
async fn update(
    c: &mut ProjectClient,
    id: &str,
    rev: u64,
    f: impl FnOnce(&mut v1::UpdateProjectRequest),
) -> v1::Receipt {
    let mut r = v1::UpdateProjectRequest {
        meta: meta(pt(id), rev),
        ..Default::default()
    };
    f(&mut r);
    c.update_project(r).await.unwrap().into_inner()
}
async fn get_proj(c: &mut ProjectClient, id: &str) -> v1::GetProjectResponse {
    c.get_project(v1::GetProjectRequest {
        target: Some(pt(id)),
    })
    .await
    .unwrap()
    .into_inner()
}
async fn get_fav(
    c: &mut ProjectClient,
    id: &str,
) -> Result<v1::GetProjectFaviconResponse, tonic::Status> {
    c.get_project_favicon(v1::GetProjectFaviconRequest {
        target: Some(pt(id)),
    })
    .await
    .map(tonic::Response::into_inner)
}
async fn set_fav(c: &mut ProjectClient, id: &str, path: &str, rev: &mut u64) {
    let r = update(c, id, *rev, |q| q.favicon_path = Some(path.into())).await;
    assert_accepted(&r);
    *rev = r.revision;
}
async fn list_ids(c: &mut ProjectClient, f: v1::ProjectArchiveFilter) -> Vec<String> {
    row_ids(
        c.list_projects(v1::ListProjectRecordsRequest {
            window: None,
            archive_filter: Some(f as i32),
        })
        .await
        .unwrap()
        .into_inner()
        .rows,
    )
}

type EventSub = (
    tokio::sync::mpsc::Sender<v1::ClientFrame>,
    tonic::Streaming<v1::ServerFrame>,
);

async fn sub_ready(live: &Live, id: &str, pid: &str, collection: &str, cursor: u64) -> EventSub {
    let (tx, rx) = tokio::sync::mpsc::channel(4);
    let mut stream = live
        .events(&live.owner())
        .sync_events(tokio_stream::wrappers::ReceiverStream::new(rx))
        .await
        .unwrap()
        .into_inner();
    tx.send(v1::ClientFrame {
        frame: Some(v1::client_frame::Frame::Subscribe(v1::SubscribeRequest {
            interest_id: id.into(),
            generation: 1,
            target: Some(pt(pid)),
            collection: collection.into(),
            after_cursor: Some(cursor),
            stream_epoch: Some(live.daemon.stream_epoch().into()),
            ..Default::default()
        })),
    })
    .await
    .unwrap();
    assert!(matches!(
        tokio::time::timeout(DEADLINE, stream.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .frame,
        Some(v1::server_frame::Frame::Ready(_))
    ));
    (tx, stream)
}
fn row_ids(rows: Vec<v1::Project>) -> Vec<String> {
    rows.into_iter()
        .filter_map(|p| p.r#ref.map(|r| r.id))
        .collect()
}

async fn mk_mission(
    c: &mut MissionClient,
    pid: &str,
    goal: &str,
    target_folders: Vec<String>,
) -> v1::Receipt {
    c.create_mission(v1::CreateMissionRequest {
        meta: meta(pt(pid), 0),
        goal: goal.into(),
        target_folders,
        runtime_mode: Some(v1::RuntimeMode::FullAccess as i32),
        interaction_mode: Some(v1::InteractionMode::Default as i32),
        worktree_policy: Some(v1::WorktreePolicy::IsolatedPerLane as i32),
        ..Default::default()
    })
    .await
    .unwrap()
    .into_inner()
}

#[tokio::test]
async fn project_crud_icons_colors_conflicts_and_reopen_persistence() {
    let state_dir = TestDir::new("proj-feat-crud");
    let live = Live::start(open_seeded(&state_dir, clock())).await;
    let mut c = live.projects(&live.owner());

    let init = v1::ProjectSettings {
        icon: Some(lucide("rocket", "indigo")),
        favicon_path: "brand/icon.svg".into(),
        ..Default::default()
    };
    let created = upsert(&mut c, "proj-crud", "Alpha", Some(init)).await;
    assert_accepted(&created);
    let mut rev = created.revision;
    let got = get_proj(&mut c, "proj-crud").await.project.unwrap();
    assert_eq!(
        (got.name.as_str(), got.settings.unwrap().icon),
        ("Alpha", Some(lucide("rocket", "indigo")))
    );

    for color in PROJECT_COLORS {
        let r = update(&mut c, "proj-crud", rev, |q| {
            q.set_icon = true;
            q.icon = Some(lucide("folder", color));
        })
        .await;
        assert_accepted(&r);
        rev = r.revision;
    }
    let bad = update(&mut c, "proj-crud", rev, |q| {
        q.set_icon = true;
        q.icon = Some(lucide("folder", "neon"));
    })
    .await;
    assert_rejected(&bad, v1::IssueCode::InvalidArgument);

    for ic in [emoji("🚀", "emerald"), mono("AK", "rose")] {
        let r = update(&mut c, "proj-crud", rev, |q| {
            q.set_icon = true;
            q.icon = Some(ic.clone());
        })
        .await;
        assert_accepted(&r);
        rev = r.revision;
        assert_eq!(
            get_proj(&mut c, "proj-crud")
                .await
                .project
                .unwrap()
                .settings
                .unwrap()
                .icon,
            Some(ic)
        );
    }

    let renamed = update(&mut c, "proj-crud", rev, |q| {
        q.name = Some("Alpha Renamed".into())
    })
    .await;
    assert_accepted(&renamed);
    rev = renamed.revision;
    assert_rejected(
        &update(&mut c, "proj-crud", rev - 1, |q| {
            q.name = Some("Stale".into())
        })
        .await,
        v1::IssueCode::RevisionConflict,
    );
    assert_rejected(
        &update(&mut c, "proj-crud", rev, |q| {
            q.icon = Some(lucide("code", "blue"))
        })
        .await,
        v1::IssueCode::InvalidArgument,
    );

    live.shutdown().await;
    let reopened = Live::start(open_seeded(&state_dir, clock())).await;
    let mut c2 = reopened.projects(&reopened.owner());
    let p = get_proj(&mut c2, "proj-crud").await.project.unwrap();
    let s = p.settings.unwrap();
    assert_eq!(
        (p.name.as_str(), s.icon, s.favicon_path.as_str()),
        ("Alpha Renamed", Some(mono("AK", "rose")), "brand/icon.svg")
    );
    reopened.shutdown().await;
}

#[tokio::test]
async fn project_favicon_jail_auto_detect_explicit_and_escapes() {
    let state_dir = TestDir::new("proj-feat-favicon-state");
    let (_w, root) = workdir("proj-feat-favicon-root");
    #[cfg(unix)]
    let (_o, outside) = workdir("proj-feat-favicon-outside");
    let live = Live::start(open_seeded(&state_dir, clock())).await;
    let mut c = live.projects(&live.owner());

    let r = upsert(
        &mut c,
        "proj-fav",
        "Favicon",
        folders(vec![tf(root.to_string_lossy())]),
    )
    .await;
    assert_accepted(&r);
    let mut rev = r.revision;
    assert!(!get_fav(&mut c, "proj-fav").await.unwrap().found);

    std::fs::create_dir_all(root.join("public")).unwrap();
    std::fs::write(root.join("public/favicon.png"), b"png-data").unwrap();
    let res = get_fav(&mut c, "proj-fav").await.unwrap();
    assert_eq!(
        (
            res.found,
            res.resolved_path.as_str(),
            res.media_type.as_str()
        ),
        (true, "public/favicon.png", "image/png")
    );
    assert_eq!(res.sha256, hex::encode(Sha256::digest(b"png-data")));

    std::fs::write(root.join("favicon.svg"), b"<svg/>").unwrap();
    let top = get_fav(&mut c, "proj-fav").await.unwrap();
    assert_eq!(
        (top.resolved_path.as_str(), top.media_type.as_str()),
        ("favicon.svg", "image/svg+xml")
    );

    std::fs::create_dir_all(root.join("assets")).unwrap();
    std::fs::write(root.join("assets/logo.webp"), b"webp-bytes").unwrap();
    set_fav(&mut c, "proj-fav", "assets/logo.webp", &mut rev).await;
    let exp = get_fav(&mut c, "proj-fav").await.unwrap();
    assert_eq!(
        (exp.media_type.as_str(), exp.data.as_slice()),
        ("image/webp", b"webp-bytes".as_slice())
    );

    set_fav(&mut c, "proj-fav", "assets/missing.png", &mut rev).await;
    assert!(!get_fav(&mut c, "proj-fav").await.unwrap().found);
    assert_rejected(
        &update(&mut c, "proj-fav", rev, |q| {
            q.favicon_path = Some("../secret.svg".into())
        })
        .await,
        v1::IssueCode::InvalidArgument,
    );

    live.daemon.host(|tx| {
        let mut p = tx.get::<v1::Project>("proj-fav").cloned().unwrap();
        p.settings = None;
        tx.put(p);
        tx.sql().execute("UPDATE project_settings SET favicon_path = '../secret.svg' WHERE project_id = 'proj-fav'", []).unwrap();
        Ok(())
    }).await.unwrap().unwrap();
    assert_eq!(
        get_fav(&mut c, "proj-fav").await.unwrap_err().code(),
        Code::InvalidArgument
    );

    std::fs::write(
        root.join("assets/huge.png"),
        vec![b'z'; MAX_FAVICON_BYTES + 1],
    )
    .unwrap();
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut bad_paths = vec!["assets/huge.png"];
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        std::fs::write(outside.join("secret.svg"), b"<svg>s</svg>").unwrap();
        symlink(outside.join("secret.svg"), root.join("assets/leaf.svg")).unwrap();
        symlink(&outside, root.join("linked")).unwrap();
        bad_paths.extend(["assets/leaf.svg", "linked/secret.svg"]);
    }
    for path in bad_paths {
        set_fav(&mut c, "proj-fav", path, &mut rev).await;
        assert_eq!(
            get_fav(&mut c, "proj-fav").await.unwrap_err().code(),
            Code::InvalidArgument,
            "{path}"
        );
    }
    live.shutdown().await;
}

#[tokio::test]
async fn project_archive_filter_and_mission_preservation() {
    let state_dir = TestDir::new("proj-feat-archive");
    let live = Live::start(open_seeded(&state_dir, clock())).await;
    let mut projects = live.projects(&live.owner());
    let mut missions = live.missions(&live.owner());

    for (id, name) in [("proj-active", "Active"), ("proj-arch", "Archived")] {
        assert_accepted(&upsert(&mut projects, id, name, None).await);
    }
    let m_rec = mk_mission(&mut missions, "proj-arch", "Keep intact", vec![]).await;
    assert_accepted(&m_rec);
    let mid = m_rec.result.unwrap().id;

    let arch = update(&mut projects, "proj-arch", 1, |q| q.archived = Some(true)).await;
    assert_accepted(&arch);
    let all = list_ids(&mut projects, v1::ProjectArchiveFilter::All).await;
    let active = list_ids(&mut projects, v1::ProjectArchiveFilter::ActiveOnly).await;
    let archived = list_ids(&mut projects, v1::ProjectArchiveFilter::ArchivedOnly).await;
    assert!(all.contains(&"proj-active".into()) && all.contains(&"proj-arch".into()));
    assert!(active.contains(&"proj-active".into()) && !active.contains(&"proj-arch".into()));
    assert_eq!(archived, vec!["proj-arch".to_owned()]);

    let rows = missions
        .list_missions(v1::ListMissionsRequest { window: None })
        .await
        .unwrap()
        .into_inner()
        .rows;
    assert!(
        rows.iter()
            .any(|m| m.r#ref.as_ref().is_some_and(|r| r.id == mid))
    );

    assert_accepted(
        &update(&mut projects, "proj-arch", arch.revision, |q| {
            q.archived = Some(false)
        })
        .await,
    );
    assert!(
        list_ids(&mut projects, v1::ProjectArchiveFilter::ActiveOnly)
            .await
            .contains(&"proj-arch".into())
    );
    live.shutdown().await;
}

#[tokio::test]
async fn multirepo_tracked_folders_mission_binding_and_workspace_resolution() {
    let state_dir = TestDir::new("proj-feat-multirepo-state");
    let (_w, work) = workdir("proj-feat-multirepo-work");
    let live = Live::start(open_seeded(&state_dir, clock())).await;
    let mut projects = live.projects(&live.owner());
    let mut missions = live.missions(&live.owner());

    let dirs: Vec<v1::TrackedFolder> = (0..129)
        .map(|i| {
            let p = work.join(format!("repo-{i:03}"));
            std::fs::create_dir(&p).unwrap();
            tf(p.to_string_lossy())
        })
        .collect();
    assert_accepted(
        &upsert(
            &mut projects,
            "proj-128",
            "Cap 128",
            folders(dirs[..128].to_vec()),
        )
        .await,
    );
    assert_rejected(
        &upsert(&mut projects, "proj-129", "Cap 129", folders(dirs.clone())).await,
        v1::IssueCode::InvalidArgument,
    );

    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut bad = vec![
        vec![dirs[0].clone(), dirs[0].clone()],
        vec![tf("relative/path")],
        vec![tf(format!("{}/../repo-000", dirs[0].path))],
        vec![tf(format!("{}\0bad", dirs[0].path))],
    ];
    #[cfg(unix)]
    {
        let sym = work.join("sym-repo");
        std::os::unix::fs::symlink(work.join("repo-000"), &sym).unwrap();
        bad.push(vec![tf(sym.to_string_lossy())]);
    }
    for (i, set) in bad.into_iter().enumerate() {
        assert_rejected(
            &upsert(&mut projects, &format!("proj-bad-{i}"), "Bad", folders(set)).await,
            v1::IssueCode::InvalidArgument,
        );
    }

    let (repo_a, repo_b, unknown) = (
        dirs[0].path.clone(),
        dirs[1].path.clone(),
        dirs[2].path.clone(),
    );
    let mp = upsert(
        &mut projects,
        "proj-multi",
        "Multi",
        folders(vec![dirs[0].clone(), dirs[1].clone()]),
    )
    .await;
    assert_accepted(&mp);
    assert_rejected(
        &mk_mission(&mut missions, "proj-multi", "Bad", vec![unknown]).await,
        v1::IssueCode::InvalidArgument,
    );

    let ok_m = mk_mission(
        &mut missions,
        "proj-multi",
        "Multi",
        vec![format!("{repo_b}/"), repo_a.clone()],
    )
    .await;
    assert_accepted(&ok_m);
    let mid = ok_m.result.unwrap().id;
    let (root_id, saved) = live.daemon.read(|s| {
        let m = s.get::<v1::Mission>(&mid).unwrap();
        let meta_f = s
            .internal
            .missions
            .get(&mid)
            .unwrap()
            .target_folders
            .clone();
        assert_eq!(m.target_folders, meta_f);
        (m.root_id.clone(), meta_f)
    });
    assert_eq!(saved, vec![repo_b.clone(), repo_a.clone()]);

    let resolver = WorkspaceResolver::new([])
        .unwrap()
        .with_state_dir(state_dir.path());
    assert_eq!(
        live.daemon
            .read(|s| resolver.resolve_agent(s, &root_id))
            .unwrap(),
        PathBuf::from(&repo_b)
    );
    let key = SessionKey {
        agent_id: root_id.clone(),
        harness_key: "h".into(),
        provider_key: "p".into(),
        account_key: "a".into(),
    };
    let spec = live.daemon.read(|s| resolver.launch_spec(s, &key)).unwrap();
    assert_eq!(spec.cwd, PathBuf::from(&repo_b));
    assert_eq!(
        serde_json::from_str::<Vec<String>>(&spec.env[ENV_TARGET_FOLDERS]).unwrap(),
        vec![repo_b.clone(), repo_a.clone()]
    );
    assert_eq!(
        serde_json::from_str::<Vec<String>>(&spec.env[ENV_TRACKED_FOLDERS]).unwrap(),
        vec![repo_a, repo_b]
    );

    assert_accepted(
        &update(&mut projects, "proj-multi", mp.revision, |q| {
            q.set_tracked_folders = true;
            q.tracked_folders = vec![dirs[0].clone()];
        })
        .await,
    );
    assert!(matches!(
        live.daemon.read(|s| resolver.resolve_agent(s, &root_id)),
        Err(WorkspaceError::Invalid { .. })
    ));
    live.shutdown().await;
}

#[tokio::test]
async fn project_authz_and_sync_events_project_filter() {
    let state_dir = TestDir::new("proj-feat-authz-stream");
    let live = Live::start(open_seeded(&state_dir, clock())).await;
    let mut owner_proj = live.projects(&live.owner());
    for (id, name) in [("proj-a", "A"), ("proj-b", "B")] {
        assert_accepted(&upsert(&mut owner_proj, id, name, None).await);
    }

    let mut phone = live.projects(&Live::phone());
    let mut pmeta = meta(pt("proj-a"), 1).unwrap();
    pmeta.device_id = ids::DEVICE_PHONE.into();
    let req = v1::UpdateProjectRequest {
        meta: Some(pmeta),
        set_tracked_folders: true,
        ..Default::default()
    };
    assert_eq!(
        phone.update_project(req).await.unwrap_err().code(),
        Code::PermissionDenied
    );

    let minted = McpTokenAuthority::new()
        .unwrap()
        .mint_agent_token(
            &live.daemon,
            MintTokenSpec {
                agent_id: ids::AGENT_COORDINATOR.into(),
                role_key: "coordinator".into(),
                mission_id: ids::MISSION_LIVE.into(),
                owner_epoch: 1,
                pin_generation: 1,
            },
        )
        .await
        .unwrap();
    let mut agent = live.projects(&Caller(
        Some(ids::AGENT_COORDINATOR.into()),
        akort_daemon_kernel::identity::agent_device_id(ids::AGENT_COORDINATOR),
        minted.bearer.to_string(),
    ));
    assert_eq!(
        agent
            .list_projects(v1::ListProjectRecordsRequest::default())
            .await
            .unwrap_err()
            .code(),
        Code::PermissionDenied
    );

    let cursor = get_proj(&mut owner_proj, "proj-a").await.at.unwrap().cursor;
    let (tx, mut stream) = sub_ready(&live, "watch-proj-a", "proj-a", "projects", cursor).await;

    assert_accepted(&update(&mut owner_proj, "proj-b", 1, |q| q.name = Some("B2".into())).await);
    assert_accepted(&update(&mut owner_proj, "proj-a", 1, |q| q.name = Some("A2".into())).await);

    let mut received = None;
    for _ in 0..8 {
        if let Some(v1::server_frame::Frame::Delta(d)) =
            tokio::time::timeout(DEADLINE, stream.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap()
                .frame
            && let Some(ev) = d.event
            && let Some(v1::event::Change::Project(proj)) = ev.change
        {
            received = Some(proj);
            break;
        }
    }
    let proj = received.expect("expected Change::Project for proj-a");
    assert_eq!(
        (
            proj.r#ref.as_ref().map(|r| r.id.as_str()),
            proj.name.as_str()
        ),
        (Some("proj-a"), "A2")
    );
    drop(tx);
    live.shutdown().await;
}

#[tokio::test]
async fn security_and_id_collision_regressions() {
    let state_dir = TestDir::new("proj-feat-sec-regressions");
    let (_w, work) = workdir("proj-feat-sec-work");
    let (repo_a, repo_b) = (work.join("repo-a"), work.join("repo-b"));
    std::fs::create_dir(&repo_a).unwrap();
    std::fs::create_dir(&repo_b).unwrap();
    std::fs::write(repo_b.join("favicon.svg"), b"<svg>secret</svg>").unwrap();
    let (a_s, b_s) = (
        repo_a.to_string_lossy().into_owned(),
        repo_b.to_string_lossy().into_owned(),
    );

    let live = Live::start(open_seeded(&state_dir, clock())).await;
    let (mut owner_proj, mut owner_m) =
        (live.projects(&live.owner()), live.missions(&live.owner()));
    let mut phone_proj = live.projects(&Live::phone());

    // #3: Explicit "project-000001" and next sequence ID are never overwritten by an UpsertProject without an ID.
    let pinned = v1::ProjectSettings {
        icon: Some(emoji("🔥", "orange")),
        tracked_folders: vec![tf(a_s.clone())],
        ..Default::default()
    };
    assert_accepted(
        &upsert(
            &mut owner_proj,
            "project-000001",
            "Explicit",
            Some(pinned.clone()),
        )
        .await,
    );
    let auto_u = owner_proj
        .upsert_project(v1::UpsertProjectRequest {
            meta: meta(local(), 0),
            name: "Auto Upsert".into(),
            workspace_ref: None,
            settings: None,
        })
        .await
        .unwrap()
        .into_inner();
    assert_accepted(&auto_u);
    let auto_u_id = auto_u.result.unwrap().id;
    assert_ne!(auto_u_id, "project-000001");
    let next_id = format!(
        "project-{:06}",
        live.daemon.read(|s| s.internal.sequence + 1)
    );
    assert_accepted(&upsert(&mut owner_proj, &next_id, "Pinned Next", None).await);
    let auto_w = owner_proj
        .upsert_project(v1::UpsertProjectRequest {
            meta: meta(local(), 0),
            name: "Auto Workspace".into(),
            workspace_ref: Some(v1::Ref {
                kind: "workspaces".into(),
                id: "ws-auto".into(),
                ..Default::default()
            }),
            settings: None,
        })
        .await
        .unwrap()
        .into_inner();
    assert_accepted(&auto_w);
    let auto_w_id = auto_w.result.unwrap().id;
    assert!(auto_w_id != "project-000001" && auto_w_id != next_id && auto_w_id != auto_u_id);
    let intact = get_proj(&mut owner_proj, "project-000001")
        .await
        .project
        .unwrap();
    assert_eq!(
        (intact.name.as_str(), intact.settings.unwrap().icon),
        ("Explicit", pinned.icon)
    );
    assert_eq!(
        get_proj(&mut owner_proj, &next_id)
            .await
            .project
            .unwrap()
            .name,
        "Pinned Next"
    );

    // #1: A paired device cannot store a dir_binding, and a stored unadmitted one serves no favicon or mission target.
    let binding = v1::Ref {
        kind: "dir_binding".into(),
        id: b_s.clone(),
        ..Default::default()
    };
    let mut lm = meta(local(), 0).unwrap();
    lm.device_id = ids::DEVICE_PHONE.into();
    let refused = phone_proj
        .upsert_project(v1::UpsertProjectRequest {
            meta: Some(lm),
            name: "Unadmitted".into(),
            workspace_ref: Some(binding.clone()),
            settings: None,
        })
        .await;
    assert_eq!(refused.unwrap_err().code(), Code::PermissionDenied);
    let unadmitted = "proj-unadmitted";
    live.daemon
        .host(move |tx| {
            tx.put(v1::Project {
                r#ref: Some(tx.make_ref("projects", unadmitted, 1)),
                name: "Unadmitted".into(),
                workspace_ref: Some(binding),
                ..Default::default()
            });
            Ok(())
        })
        .await
        .unwrap()
        .unwrap();
    let fav = get_fav(&mut phone_proj, unadmitted).await.unwrap();
    assert!(!fav.found && fav.data.is_empty());
    assert_rejected(
        &mk_mission(&mut owner_m, unadmitted, "Unadmitted", vec![b_s.clone()]).await,
        v1::IssueCode::InvalidArgument,
    );

    // #2: Paired device cannot clear tracked_folders via UpsertProject or UpdateProject, but metadata edits work.
    let created = upsert(
        &mut owner_proj,
        "proj-owned",
        "Owned",
        folders(vec![tf(a_s.clone())]),
    )
    .await;
    assert_accepted(&created);
    let mut pm = meta(pt("proj-owned"), created.revision).unwrap();
    pm.device_id = ids::DEVICE_PHONE.into();
    let r1 = phone_proj
        .upsert_project(v1::UpsertProjectRequest {
            meta: Some(pm.clone()),
            name: "Wipe".into(),
            workspace_ref: None,
            settings: folders(vec![]),
        })
        .await;
    assert_eq!(r1.unwrap_err().code(), Code::PermissionDenied);
    let r2 = phone_proj
        .update_project(v1::UpdateProjectRequest {
            meta: Some(pm.clone()),
            set_tracked_folders: true,
            ..Default::default()
        })
        .await;
    assert_eq!(r2.unwrap_err().code(), Code::PermissionDenied);
    let ok_edit = phone_proj
        .update_project(v1::UpdateProjectRequest {
            meta: Some(pm),
            archived: Some(true),
            set_icon: true,
            icon: Some(lucide("star", "amber")),
            ..Default::default()
        })
        .await
        .unwrap()
        .into_inner();
    assert_accepted(&ok_edit);
    let kept = get_proj(&mut owner_proj, "proj-owned")
        .await
        .project
        .unwrap()
        .settings
        .unwrap();
    assert!(kept.archived && kept.icon == Some(lucide("star", "amber")));
    assert_eq!(kept.tracked_folders.len(), 1);
    assert_eq!(kept.tracked_folders[0].path, a_s);

    // #4: Tracked-only project with empty target_folders launches on tracked_folders[0].
    let tracked = upsert(
        &mut owner_proj,
        "proj-tracked",
        "Tracked",
        folders(vec![tf(a_s), tf(b_s)]),
    )
    .await;
    assert_accepted(&tracked);
    let m_def = mk_mission(&mut owner_m, "proj-tracked", "Default", vec![]).await;
    assert_accepted(&m_def);
    let mid = m_def.result.unwrap().id;
    let root_id = live
        .daemon
        .read(|s| s.get::<v1::Mission>(&mid).unwrap().root_id.clone());
    let resolver = WorkspaceResolver::new([])
        .unwrap()
        .with_state_dir(state_dir.path());
    assert_eq!(
        live.daemon
            .read(|s| resolver.resolve_agent(s, &root_id))
            .unwrap(),
        repo_a
    );
    live.shutdown().await;
}

#[tokio::test]
async fn project_list_target_filter_and_wildcard_stream() {
    let state_dir = TestDir::new("proj-feat-scope");
    let live = Live::start(open_seeded(&state_dir, clock())).await;
    let (mut projects, mut missions) = (live.projects(&live.owner()), live.missions(&live.owner()));
    assert_accepted(&upsert(&mut projects, "proj-s1", "Scope 1", None).await);
    assert_accepted(&upsert(&mut projects, "proj-s2", "Scope 2", None).await);

    // #7a: ListProjects honors window.target.project_id.
    let win = Some(v1::Window {
        target: Some(pt("proj-s1")),
        ..Default::default()
    });
    let listed = projects.list_projects(v1::ListProjectRecordsRequest {
        window: win,
        archive_filter: None,
    });
    assert_eq!(
        row_ids(listed.await.unwrap().into_inner().rows),
        vec!["proj-s1"]
    );

    // #7b: project_id-scoped wildcard SyncEvents receives Mission + child events for p1 and excludes p2.
    let cursor = get_proj(&mut projects, "proj-s1").await.at.unwrap().cursor;
    let (tx, mut stream) = sub_ready(&live, "watch-p1-all", "proj-s1", "*", cursor).await;

    let m2 = mk_mission(&mut missions, "proj-s2", "P2 work", vec![]).await;
    let m1 = mk_mission(&mut missions, "proj-s1", "P1 work", vec![]).await;
    assert_accepted(&m2);
    assert_accepted(&m1);
    let (m1_id, m2_id) = (m1.result.unwrap().id, m2.result.unwrap().id);
    let (m1_root, m2_root) = live.daemon.read(|s| {
        (
            s.get::<v1::Mission>(&m1_id).unwrap().root_id.clone(),
            s.get::<v1::Mission>(&m2_id).unwrap().root_id.clone(),
        )
    });

    let (mut saw_m, mut saw_a, mut saw_t) = (false, false, false);
    for _ in 0..16 {
        let Some(Ok(frame)) = tokio::time::timeout(DEADLINE, stream.next()).await.unwrap() else {
            break;
        };
        if let Some(v1::server_frame::Frame::Delta(d)) = frame.frame
            && let Some(ev) = d.event
            && let Some(change) = ev.change
        {
            match change {
                v1::event::Change::Mission(m) => {
                    assert_eq!(m.project_id, "proj-s1");
                    saw_m = true;
                }
                v1::event::Change::Agent(a) => {
                    let aid = a.r#ref.unwrap().id;
                    assert_ne!(aid, m2_root);
                    if aid == m1_root {
                        saw_a = true;
                    }
                }
                v1::event::Change::TranscriptItem(t) => {
                    assert_eq!(t.thread_id, format!("thread-{m1_root}"));
                    saw_t = true;
                }
                _ => {}
            }
            if saw_m && saw_a && saw_t {
                break;
            }
        }
    }
    assert!(
        saw_m && saw_a && saw_t,
        "expected Mission, Agent, TranscriptItem for proj-s1"
    );
    drop(tx);
    live.shutdown().await;
}
