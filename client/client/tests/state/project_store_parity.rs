//! Project store sync, replay-gap reconciliation, and Shadow <-> live loopback gRPC parity.

use crate::common;
use crate::common::project_parity::{run_scope_parity_scenario, run_security_parity_scenario};
use crate::common::{
    LiveDaemon, TempDir, issue_code, live_env, meta, phase, project_icon as icon,
    project_id as pid, project_rev as prev, project_row, scope, shadow, target,
    tracked_folder as folder, until, within,
};
use akort_client::shadow::atlas::{MISSION_USAGE, PROJECT_ATLAS, PROJECT_BEACON};
use akort_client::{
    AkortStore, BackendMode, ClientError, GrpcAuth, InterestPhase, StoreSnapshot,
    connect_with_auth, v1,
};
use akort_proto::{MAX_FAVICON_BYTES, PROJECT_COLORS};
use v1::IssueCode::{InvalidArgument, RevisionConflict};
use v1::ReceiptPhase::{Completed, Rejected};

enum Field {
    Name(&'static str),
    Archived(bool),
    Icon(v1::ProjectIcon),
    Favicon(&'static str),
}

async fn set_field(
    s: &AkortStore,
    id: &str,
    rev: u64,
    f: Field,
) -> Result<v1::Receipt, ClientError> {
    let (mut n, mut a, mut si, mut ic, mut fv) = (None, None, false, None, None);
    match f {
        Field::Name(v) => n = Some(v.into()),
        Field::Archived(v) => a = Some(v),
        Field::Icon(v) => {
            si = true;
            ic = Some(v);
        }
        Field::Favicon(v) => fv = Some(v.into()),
    }
    s.update_project(id, n, a, si, ic, fv, false, vec![], Some(rev))
        .await
}

fn is_archived(s: &StoreSnapshot, id: &str) -> bool {
    s.projects
        .get(id)
        .and_then(|p| p.settings.as_ref())
        .is_some_and(|st| st.archived)
}

fn is_invalid<T>(r: Result<T, ClientError>) -> bool {
    matches!(r, Err(ClientError::InvalidArgument(_)))
}

fn rej(r: &v1::Receipt) -> (v1::ReceiptPhase, Option<v1::IssueCode>) {
    (phase(r), issue_code(r))
}

async fn mk_mission(store: &AkortStore, id: &str, title: &str, fs: Vec<String>) -> v1::Receipt {
    let (rm, im, wp) = (
        v1::RuntimeMode::FullAccess,
        v1::InteractionMode::Default,
        v1::WorktreePolicy::IsolatedPerLane,
    );
    store
        .create_mission_with_folders(id, "", Some(title.into()), rm, im, wp, None, fs)
        .await
        .unwrap()
}

async fn list_ids(store: &AkortStore, f: v1::ProjectArchiveFilter) -> Vec<String> {
    let r = store
        .list_project_records(Some(f), Default::default())
        .await
        .unwrap();
    r.rows.into_iter().map(|p| pid(&p).to_owned()).collect()
}

#[tokio::test]
async fn store_sync_live_deltas_and_archive_partition() {
    let (client, _) = shadow();
    let store = AkortStore::new(client, scope());
    store.open_environment_interest();
    store.start();
    let init = until(&store, live_env).await;
    assert!(
        init.projects.contains_key(PROJECT_ATLAS) && init.projects.contains_key(PROJECT_BEACON)
    );

    let (fa, fb) = (TempDir::new("store-a"), TempDir::new("store-b"));
    let sz = v1::ProjectSettings {
        icon: Some(icon(0, "rocket", PROJECT_COLORS[0])),
        favicon_path: "favicon.svg".into(),
        archived: false,
        tracked_folders: vec![folder(format!("{}/", fa.path_str()), "")],
    };
    let r1 = store
        .upsert_project(Some("proj-z"), "alpha", None, sz, None)
        .await
        .unwrap();
    let sa = v1::ProjectSettings {
        icon: Some(icon(1, "🧭", "teal")),
        ..Default::default()
    };
    let r2 = store
        .upsert_project(Some("proj-a"), "Alpha", None, sa, None)
        .await
        .unwrap();
    assert_eq!((phase(&r1), phase(&r2)), (Completed, Completed));

    let snap = until(&store, |s| {
        s.projects.contains_key("proj-z") && s.projects.contains_key("proj-a")
    })
    .await;
    let st_z = snap.projects["proj-z"].settings.as_ref().unwrap();
    assert_eq!(st_z.tracked_folders[0].path, fa.path_str());

    let mut rev = prev(&snap.projects["proj-z"]);
    for (idx, color) in PROJECT_COLORS.iter().enumerate() {
        let ic = match idx % 3 {
            0 => icon(0, "orbit", color),
            1 => icon(1, "🚀", color),
            _ => icon(2, "PZ", color),
        };
        let r = set_field(&store, "proj-z", rev, Field::Icon(ic))
            .await
            .unwrap();
        assert_eq!(phase(&r), Completed, "{color}");
        rev = r.revision;
    }
    assert!(is_invalid(
        set_field(&store, "proj-z", rev, Field::Icon(icon(0, "orbit", "neon"))).await
    ));

    let fs = vec![folder(fb.path_str(), "Web")];
    let upd = store
        .update_project(
            "proj-z",
            None,
            Some(true),
            true,
            Some(icon(2, "AL", "rose")),
            Some("public/favicon.png".into()),
            true,
            fs,
            Some(rev),
        )
        .await
        .unwrap();
    let arc_b = set_field(&store, PROJECT_BEACON, 1, Field::Archived(true))
        .await
        .unwrap();
    assert_eq!((phase(&upd), phase(&arc_b)), (Completed, Completed));

    let upd_rev = upd.revision;
    let s = until(&store, move |s| {
        s.projects.get("proj-z").is_some_and(|p| prev(p) == upd_rev)
            && is_archived(s, PROJECT_BEACON)
    })
    .await;
    let active: Vec<&str> = s.active_projects().into_iter().map(pid).collect();
    let archived: Vec<&str> = s.archived_projects().into_iter().map(pid).collect();
    assert_eq!(
        (active, archived),
        (
            vec!["proj-a", PROJECT_ATLAS],
            vec!["proj-z", PROJECT_BEACON]
        )
    );
    let pz = s.projects["proj-z"].settings.as_ref().unwrap();
    assert_eq!(pz.favicon_path, "public/favicon.png");
    assert_eq!(pz.tracked_folders[0].name, "Web");
    assert_eq!(pz.icon, Some(icon(2, "AL", "rose")));
    store.close();
}

#[tokio::test]
async fn replay_gap_prunes_deleted_projects_and_preserves_newer_deltas() {
    let (client, controls) = shadow();
    let store = AkortStore::new(client, scope());
    store.open_environment_interest();
    store.start();
    let gen0 = until(&store, live_env)
        .await
        .interest("environment")
        .unwrap()
        .generation;

    let r = store
        .upsert_project(Some("proj-del"), "Del", None, Default::default(), None)
        .await
        .unwrap();
    assert_eq!(phase(&r), Completed);
    until(&store, |s| s.projects.contains_key("proj-del")).await;

    controls.emit_project_delta(project_row(PROJECT_ATLAS, 5, "Atlas v5 live"));
    until(&store, |s| {
        s.projects.get(PROJECT_ATLAS).is_some_and(|p| prev(p) == 5)
    })
    .await;

    assert!(controls.remove_project_silently("proj-del"));
    let (paused, release) = controls.pause_next_project_list();
    controls.emit_gap("environment", "evicted");
    within(paused).await.unwrap();

    controls.emit_project_delta(project_row(PROJECT_BEACON, 3, "Beacon v3 buffered"));
    release.send(()).unwrap();

    let s2 = until(&store, move |s| {
        s.interest("environment")
            .is_some_and(|i| i.generation > gen0 && i.phase == InterestPhase::Live)
    })
    .await;
    assert!(!s2.projects.contains_key("proj-del"));
    let (a, b) = (&s2.projects[PROJECT_ATLAS], &s2.projects[PROJECT_BEACON]);
    assert_eq!((prev(a), a.name.as_str()), (5, "Atlas v5 live"));
    assert_eq!((prev(b), b.name.as_str()), (3, "Beacon v3 buffered"));
    store.close();
}

type Fav = (bool, String, String, Vec<u8>, String);
type Rej = (v1::ReceiptPhase, Option<v1::IssueCode>);

#[derive(Debug, PartialEq)]
struct ParityReport {
    upsert_rev: u64,
    fetched_name: String,
    lists: (Vec<String>, Vec<String>, Vec<String>),
    beacon_missions_preserved: bool,
    updated_settings: v1::ProjectSettings,
    conflict: (v1::ReceiptPhase, Option<v1::IssueCode>, Option<u64>),
    favicons: (Fav, Fav, Fav, bool),
    rejections: (bool, Rej, bool, bool),
    mission_ok_folders: Vec<String>,
    mission_errors: (Rej, Rej),
}

async fn run_parity_scenario(use_grpc: bool) -> ParityReport {
    let live = if use_grpc {
        Some(LiveDaemon::start_atlas().await)
    } else {
        None
    };
    let mode = live.as_ref().map_or(BackendMode::Shadow, |l| {
        BackendMode::parse(&l.endpoint).unwrap()
    });
    let tok = live.as_ref().map_or("", |l| l.daemon.owner_session_token());
    let conn = connect_with_auth(mode, Some(GrpcAuth::owner(common::DEVICE, tok)))
        .await
        .unwrap();
    let store = AkortStore::new(conn.client.clone(), scope());
    store.open_environment_interest();
    store.start();
    until(&store, live_env).await;

    let (ra, rb) = (TempDir::new("repo-a"), TempDir::new("repo-b"));
    let (outside, unattached) = (TempDir::new("outside"), TempDir::new("unattached"));
    std::fs::create_dir_all(ra.0.join("public")).unwrap();
    std::fs::write(ra.0.join("public/favicon.png"), b"png-data").unwrap();
    std::fs::write(outside.0.join("secret.svg"), b"<svg>nope</svg>").unwrap();

    let init = v1::ProjectSettings {
        icon: Some(icon(0, "layers", "indigo")),
        tracked_folders: vec![folder(format!("{}/", ra.path_str()), "")],
        ..Default::default()
    };
    let up = store
        .upsert_project(Some("proj-zeta"), "Zeta", None, init, None)
        .await
        .unwrap();
    assert_eq!(phase(&up), Completed);
    let fetched_name = store
        .get_project("proj-zeta")
        .await
        .unwrap()
        .project
        .unwrap()
        .name;

    let auto_png = store.get_project_favicon("proj-zeta").await.unwrap();
    std::fs::write(ra.0.join("favicon.svg"), b"<svg>top</svg>").unwrap();
    let auto_svg = store.get_project_favicon("proj-zeta").await.unwrap();

    let fs = vec![folder(ra.path_str(), "Core"), folder(rb.path_str(), "UI")];
    let upd = store
        .update_project(
            "proj-zeta",
            None,
            None,
            true,
            Some(icon(1, "⚡", "amber")),
            Some("public/favicon.png".into()),
            true,
            fs,
            Some(up.revision),
        )
        .await
        .unwrap();
    assert_eq!(phase(&upd), Completed);
    let mut rev = upd.revision;

    let c = set_field(&store, "proj-zeta", 1, Field::Name("Stale"))
        .await
        .unwrap();
    let conflict = (
        phase(&c),
        issue_code(&c),
        c.issue.as_ref().and_then(|i| i.current_revision),
    );
    let explicit_png = store.get_project_favicon("proj-zeta").await.unwrap();

    rev = set_field(
        &store,
        "proj-zeta",
        rev,
        Field::Favicon("assets/missing.png"),
    )
    .await
    .unwrap()
    .revision;
    let missing_found = store.get_project_favicon("proj-zeta").await.unwrap().found;
    let trav_c =
        is_invalid(set_field(&store, "proj-zeta", rev, Field::Favicon("../secret.svg")).await);
    let rt = v1::Target {
        project_id: Some("proj-zeta".into()),
        ..target()
    };
    let raw_req = v1::UpdateProjectRequest {
        meta: meta(rt, rev),
        favicon_path: Some("../secret.svg".into()),
        ..Default::default()
    };
    let raw_trav = conn.client.update_project(raw_req).await.unwrap();

    #[cfg(unix)]
    let sym_err = {
        std::os::unix::fs::symlink(outside.0.join("secret.svg"), ra.0.join("escape.svg")).unwrap();
        rev = set_field(&store, "proj-zeta", rev, Field::Favicon("escape.svg"))
            .await
            .unwrap()
            .revision;
        is_invalid(store.get_project_favicon("proj-zeta").await)
    };
    #[cfg(not(unix))]
    let sym_err = true;

    std::fs::write(ra.0.join("huge.png"), vec![b'x'; MAX_FAVICON_BYTES + 1]).unwrap();
    let _ = set_field(&store, "proj-zeta", rev, Field::Favicon("huge.png"))
        .await
        .unwrap();
    let big_err = is_invalid(store.get_project_favicon("proj-zeta").await);

    let arc = set_field(&store, PROJECT_BEACON, 1, Field::Archived(true))
        .await
        .unwrap();
    assert_eq!(phase(&arc), Completed);
    let beacon_missions_preserved = until(&store, |s| is_archived(s, PROJECT_BEACON))
        .await
        .missions
        .contains_key(MISSION_USAGE);

    let lists = (
        list_ids(&store, v1::ProjectArchiveFilter::All).await,
        list_ids(&store, v1::ProjectArchiveFilter::ActiveOnly).await,
        list_ids(&store, v1::ProjectArchiveFilter::ArchivedOnly).await,
    );

    let ok_m = mk_mission(&store, "proj-zeta", "Folder scoped", vec![ra.path_str()]).await;
    assert_eq!(phase(&ok_m), Completed);
    let mid = ok_m.result.unwrap().id;
    let snap_m = until(&store, move |s| s.missions.contains_key(&mid)).await;
    let scrub = |p: &str| {
        p.replace(&ra.path_str(), "<repo-a>")
            .replace(&rb.path_str(), "<repo-b>")
    };
    let m = snap_m
        .missions
        .values()
        .find(|m| m.title == "Folder scoped")
        .unwrap();
    let mission_ok_folders = m.target_folders.iter().map(|p| scrub(p)).collect();
    let bad_m = mk_mission(&store, "proj-zeta", "Bad", vec![unattached.path_str()]).await;
    let bad_empty = mk_mission(&store, PROJECT_BEACON, "Empty", vec![unattached.path_str()]).await;

    let proj = store
        .get_project("proj-zeta")
        .await
        .unwrap()
        .project
        .unwrap();
    let mut updated_settings = proj.settings.unwrap();
    for f in &mut updated_settings.tracked_folders {
        f.path = scrub(&f.path);
    }
    let norm = |r: v1::GetProjectFaviconResponse| {
        (r.found, r.media_type, r.resolved_path, r.data, r.sha256)
    };
    store.close();
    drop(live);

    ParityReport {
        upsert_rev: up.revision,
        fetched_name,
        lists,
        beacon_missions_preserved,
        updated_settings,
        conflict,
        favicons: (
            norm(auto_png),
            norm(auto_svg),
            norm(explicit_png),
            missing_found,
        ),
        rejections: (trav_c, rej(&raw_trav), sym_err, big_err),
        mission_ok_folders,
        mission_errors: (rej(&bad_m), rej(&bad_empty)),
    }
}

#[tokio::test]
async fn shadow_and_live_daemon_project_parity() {
    let (s, g) = (
        run_parity_scenario(false).await,
        run_parity_scenario(true).await,
    );
    assert_eq!(s, g);
    assert_eq!(s.lists.0, vec![PROJECT_ATLAS, PROJECT_BEACON, "proj-zeta"]);
    assert_eq!(s.lists.1, vec![PROJECT_ATLAS, "proj-zeta"]);
    assert_eq!(s.lists.2, vec![PROJECT_BEACON]);
    assert!(s.beacon_missions_preserved && !s.favicons.3);
    assert_eq!(s.conflict, (Rejected, Some(RevisionConflict), Some(2)));
    assert_eq!(s.favicons.0.2, "public/favicon.png");
    assert_eq!(s.favicons.1.2, "favicon.svg");
    assert_eq!(s.favicons.2.2, "public/favicon.png");
    assert_eq!(
        s.rejections,
        (true, (Rejected, Some(InvalidArgument)), true, true)
    );
    assert_eq!(s.mission_ok_folders, vec!["<repo-a>"]);
    let bad = (Rejected, Some(InvalidArgument));
    assert_eq!(s.mission_errors, (bad, bad));
}

#[tokio::test]
async fn inflight_refresh_projects_preserves_live_create_and_blocks_deleted_resurrection() {
    let (client, controls) = shadow();
    let store = AkortStore::new(client, scope());
    store.open_environment_interest();
    store.start();
    let init = until(&store, live_env).await;
    assert!(
        init.projects.contains_key(PROJECT_ATLAS) && init.projects.contains_key(PROJECT_BEACON)
    );

    let (paused, release) = controls.pause_next_project_list();
    let refresh_store = store.clone();
    let refresh_task = tokio::spawn(async move { refresh_store.refresh_projects().await });
    within(paused).await.unwrap();

    let created = store
        .upsert_project(
            Some("proj-live-new"),
            "Created In Flight",
            None,
            Default::default(),
            None,
        )
        .await
        .unwrap();
    assert_eq!(phase(&created), Completed);
    until(&store, |s| s.projects.contains_key("proj-live-new")).await;

    assert!(controls.delete_project(PROJECT_BEACON));
    until(&store, |s| !s.projects.contains_key(PROJECT_BEACON)).await;

    release.send(()).unwrap();
    let listed = within(refresh_task).await.unwrap().unwrap();
    assert!(listed.rows.iter().any(|p| pid(p) == PROJECT_BEACON));
    assert!(!listed.rows.iter().any(|p| pid(p) == "proj-live-new"));

    let snap = store.snapshot();
    assert!(snap.projects.contains_key(PROJECT_ATLAS));
    assert!(snap.projects.contains_key("proj-live-new"));
    assert!(!snap.projects.contains_key(PROJECT_BEACON));

    let steady = store.refresh_projects().await.unwrap();
    assert!(steady.rows.iter().any(|p| pid(p) == "proj-live-new"));
    assert!(!steady.rows.iter().any(|p| pid(p) == PROJECT_BEACON));
    let snap2 = store.snapshot();
    assert!(snap2.projects.contains_key("proj-live-new"));
    assert!(!snap2.projects.contains_key(PROJECT_BEACON));
    store.close();
}

#[tokio::test]
async fn project_scoped_list_and_sync_events_parity() {
    let (s, g) = (
        run_scope_parity_scenario(false).await,
        run_scope_parity_scenario(true).await,
    );
    assert_eq!(s, g);
    assert_eq!(s.records_a, vec!["proj-scope-a"]);
    assert_eq!(s.legacy_a, vec!["proj-scope-a"]);
    assert_eq!(s.hydrated_a_only, vec!["proj-scope-a"]);
    assert_eq!(s.hydrated_a_and_b, vec!["proj-scope-a", "proj-scope-b"]);
    assert_eq!(s.stream_saw_a_mission_agent_transcript, (true, true, true));
    assert!(!s.stream_saw_b_leak);
}

#[tokio::test]
async fn shadow_and_live_daemon_project_security_and_admission_parity() {
    let (s, g) = (
        run_security_parity_scenario(false).await,
        run_security_parity_scenario(true).await,
    );
    assert_eq!(s, g);
    assert_eq!(s.phone_denied, (true, true, true, true));
    assert!(s.phone_metadata_ok && s.tracked_folder_preserved);
    let bad = (Rejected, Some(InvalidArgument));
    assert_eq!(s.admission_rejects, (bad, bad, bad, bad));
    assert!(!s.legacy_dir_favicon_found);
    assert_eq!(s.legacy_dir_mission_rejected, bad);
    assert!(s.id_collision_safe);
}
