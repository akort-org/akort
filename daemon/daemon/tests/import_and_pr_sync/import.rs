// SPDX-License-Identifier: AGPL-3.0-only
use std::path::Path;
use std::sync::Arc;

use akort_daemon_kernel::identity::Actor;
use akort_daemon_runtime::daemon::AkortDaemon;
use akort_daemon_runtime::fixture::ids;
use akort_daemon_runtime::server::AkortService;
use akort_daemon_workspace::harness::workspace::WorkspaceResolver;
use akort_proto::v1::{self, IssueCode};
use akort_rpc::v1::mission_service_server::MissionService;

use crate::common::*;

#[path = "import_live_repo.rs"]
mod live_repo;

fn seeded(name: &str) -> (TestDir, Arc<AkortDaemon>) {
    let dir = TestDir::new(name);
    let daemon = open_seeded(&dir, clock());
    (dir, daemon)
}

fn repo(dir: &TestDir) -> String {
    make_repo(dir.path())
}

fn make_repo(path: &Path) -> String {
    std::fs::create_dir_all(path.join(".git")).expect("git dir");
    std::fs::create_dir_all(path.join("src")).expect("src dir");
    std::fs::write(path.join("src/main.rs"), "fn main() {}").expect("file");
    canonical(path)
}

fn canonical(path: &Path) -> String {
    akort_daemon_kernel::fsutil::strip_windows_verbatim(
        &std::fs::canonicalize(path).expect("canonical"),
    )
    .to_string_lossy()
    .into_owned()
}

/// `base` joined with each `/`-separated segment of `rel`, so expected paths use the platform separator.
fn under(base: &str, rel: &str) -> String {
    rel.split('/')
        .fold(std::path::PathBuf::from(base), |path, segment| {
            path.join(segment)
        })
        .to_string_lossy()
        .into_owned()
}

fn meta_as(actor: &Actor, expected_revision: u64) -> Option<v1::CommandMeta> {
    Some(v1::CommandMeta {
        client_request_id: rid(),
        target: Some(local()),
        expected_revision,
        device_id: actor.device.clone(),
    })
}

fn manifest(id: &str) -> Option<v1::Ref> {
    Some(v1::Ref {
        kind: "imports".into(),
        id: id.into(),
        ..Default::default()
    })
}

async fn preview_as(daemon: &AkortDaemon, actor: &Actor, kind: &str, path: &str) -> v1::Receipt {
    daemon
        .submit(
            actor,
            v1::PreviewImportRequest {
                meta: meta_as(actor, 0),
                source_ref: Some(v1::Ref {
                    kind: kind.into(),
                    id: path.into(),
                    ..Default::default()
                }),
            },
        )
        .await
        .expect("preview transport")
}

async fn preview(daemon: &AkortDaemon, path: &str) -> v1::Receipt {
    preview_as(daemon, &owner(), "repo", path).await
}

async fn stage_as(
    daemon: &AkortDaemon,
    actor: &Actor,
    id: &str,
    rev: u64,
    policy: Option<v1::DuplicatePolicy>,
) -> v1::Receipt {
    daemon
        .submit(
            actor,
            v1::StageImportRequest {
                meta: meta_as(actor, rev),
                manifest_ref: manifest(id),
                duplicate_policy: policy.map(|p| p as i32),
                selected_item_ids: Vec::new(),
            },
        )
        .await
        .expect("stage transport")
}

async fn stage(daemon: &AkortDaemon, id: &str) -> v1::Receipt {
    stage_as(daemon, &owner(), id, 1, None).await
}

async fn commit_as(daemon: &AkortDaemon, actor: &Actor, id: &str, rev: u64) -> v1::Receipt {
    daemon
        .submit(
            actor,
            v1::CommitImportRequest {
                meta: meta_as(actor, rev),
                manifest_ref: manifest(id),
            },
        )
        .await
        .expect("commit transport")
}

async fn commit(daemon: &AkortDaemon, id: &str) -> v1::Receipt {
    commit_as(daemon, &owner(), id, 2).await
}

async fn cancel_as(daemon: &AkortDaemon, actor: &Actor, id: &str, rev: u64) -> v1::Receipt {
    daemon
        .submit(
            actor,
            v1::CancelImportRequest {
                meta: meta_as(actor, rev),
                manifest_ref: manifest(id),
            },
        )
        .await
        .expect("cancel transport")
}

async fn remove_as(
    daemon: &AkortDaemon,
    actor: &Actor,
    copy: Option<v1::Ref>,
    rev: u64,
) -> v1::Receipt {
    daemon
        .submit(
            actor,
            v1::RemoveImportRequest {
                meta: meta_as(actor, rev),
                copy_ref: copy,
            },
        )
        .await
        .expect("remove transport")
}

async fn remove(daemon: &AkortDaemon, copy: &v1::Ref) -> v1::Receipt {
    remove_as(daemon, &owner(), Some(copy.clone()), 3).await
}

/// Preview, stage and commit as the owner; returns the import id and the commit's copy ref.
async fn import_repo(daemon: &AkortDaemon, path: &str) -> (String, v1::Ref) {
    let id = import_id(&preview(daemon, path).await);
    assert_accepted(&stage(daemon, &id).await);
    let committed = commit(daemon, &id).await;
    assert_accepted(&committed);
    (id, committed.result.expect("copy ref"))
}

fn import_id(receipt: &v1::Receipt) -> String {
    assert_accepted(receipt);
    let result = receipt.result.clone().expect("manifest ref");
    assert_eq!(result.kind, "imports");
    result.id
}

fn ledger() -> rusqlite::OpenFlags {
    rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
}

fn state(daemon: &AkortDaemon, id: &str) -> String {
    let conn = rusqlite::Connection::open_with_flags(daemon.database_path(), ledger())
        .expect("open ledger");
    conn.query_row(
        "SELECT state FROM import_sessions WHERE import_id = ?1",
        [id],
        |row| row.get(0),
    )
    .expect("import row")
}

fn bound_root(daemon: &AkortDaemon, project: &str) -> Option<String> {
    let conn = rusqlite::Connection::open_with_flags(daemon.database_path(), ledger())
        .expect("open ledger");
    conn.query_row(
        "SELECT repo_root FROM project_repo_bindings WHERE project_id = ?1",
        [project],
        |row| row.get(0),
    )
    .ok()
}

fn project(daemon: &AkortDaemon, id: &str) -> Option<v1::Project> {
    daemon.read(|s| s.get::<v1::Project>(id).cloned())
}

fn projects_at(daemon: &AkortDaemon, path: &str) -> Vec<String> {
    daemon.read(|s| {
        s.rows::<v1::Project>()
            .iter()
            .filter(|(_, p)| p.workspace_ref.as_ref().is_some_and(|w| w.id == path))
            .map(|(id, _)| id.clone())
            .collect()
    })
}

fn project_count(daemon: &AkortDaemon) -> usize {
    daemon.read(|s| s.rows::<v1::Project>().len())
}

fn imports(daemon: &AkortDaemon) -> i64 {
    count(daemon, "SELECT COUNT(*) FROM import_sessions")
}

async fn create_mission(daemon: &AkortDaemon, project_id: &str) -> v1::Receipt {
    daemon
        .submit(
            &owner(),
            v1::CreateMissionRequest {
                meta: Some(v1::CommandMeta {
                    client_request_id: rid(),
                    target: Some(v1::Target {
                        project_id: Some(project_id.to_owned()),
                        ..local()
                    }),
                    expected_revision: 0,
                    device_id: owner().device,
                }),
                goal: "work in the imported repo".into(),
                runtime_mode: Some(v1::RuntimeMode::ApprovalRequired as i32),
                interaction_mode: Some(v1::InteractionMode::Default as i32),
                worktree_policy: Some(v1::WorktreePolicy::SharedCheckout as i32),
                ..Default::default()
            },
        )
        .await
        .expect("mission transport")
}

async fn set_project_repo(daemon: &AkortDaemon, project_id: &str, root: &str) -> v1::Receipt {
    daemon
        .submit(
            &owner(),
            v1::SetProjectRepoRequest {
                meta: meta_as(&owner(), 0),
                project_id: project_id.to_owned(),
                repo_root: root.to_owned(),
            },
        )
        .await
        .expect("set repo transport")
}

fn mission_root(daemon: &AkortDaemon, mission: &v1::Receipt) -> String {
    let id = mission.result.clone().expect("mission ref").id;
    daemon.read(|s| s.get::<v1::Mission>(&id).expect("mission").root_id.clone())
}

#[tokio::test]
async fn import_lifecycle_commits_a_project_and_remove_undoes_it_without_touching_files() {
    let (_dir, daemon) = seeded("import-lifecycle");
    let source = TestDir::new("import-src");
    let path = repo(&source);

    let previewed = preview(&daemon, &path).await;
    let id = import_id(&previewed);
    assert_eq!(previewed.revision, 1);
    assert_eq!(state(&daemon, &id), "previewed");
    assert!(
        projects_at(&daemon, &path).is_empty(),
        "preview creates nothing"
    );

    let staged = stage(&daemon, &id).await;
    assert_accepted(&staged);
    assert_eq!(staged.revision, 2);
    assert!(
        projects_at(&daemon, &path).is_empty(),
        "stage creates nothing"
    );

    let committed = commit(&daemon, &id).await;
    assert_accepted(&committed);
    assert_eq!(committed.revision, 3);
    assert_eq!(state(&daemon, &id), "committed");
    let copy = committed.result.clone().expect("copy ref");
    assert_eq!(copy.kind, "projects");
    assert_eq!(projects_at(&daemon, &path), vec![copy.id.clone()]);

    let removed = remove(&daemon, &copy).await;
    assert_accepted(&removed);
    assert_eq!(removed.revision, 4);
    assert_eq!(state(&daemon, &id), "removed");
    assert!(
        projects_at(&daemon, &path).is_empty(),
        "remove undoes the project"
    );
    assert_eq!(
        bound_root(&daemon, &copy.id),
        None,
        "remove undoes the binding"
    );
    assert!(
        source.path().join("src/main.rs").is_file(),
        "user files stay on disk"
    );
    assert!(source.path().join(".git").is_dir());
    shutdown(daemon);
}

#[tokio::test]
async fn cancel_rolls_back_from_previewed_and_staged_with_no_partial_rows() {
    let (_dir, daemon) = seeded("import-cancel");
    let source = TestDir::new("import-cancel-src");
    let path = repo(&source);

    let previewed = import_id(&preview(&daemon, &path).await);
    assert_accepted(&cancel_as(&daemon, &owner(), &previewed, 1).await);
    assert_eq!(state(&daemon, &previewed), "cancelled");

    let staged = import_id(&preview(&daemon, &path).await);
    assert_accepted(&stage(&daemon, &staged).await);
    assert_accepted(&cancel_as(&daemon, &owner(), &staged, 2).await);
    assert_eq!(state(&daemon, &staged), "cancelled");

    assert_rejected(
        &commit_as(&daemon, &owner(), &staged, 3).await,
        IssueCode::RevisionConflict,
    );
    assert_rejected(
        &stage_as(&daemon, &owner(), &previewed, 2, None).await,
        IssueCode::RevisionConflict,
    );
    assert!(projects_at(&daemon, &path).is_empty());
    shutdown(daemon);
}

#[tokio::test]
async fn illegal_transitions_are_rejected_and_leave_state_unchanged() {
    let (_dir, daemon) = seeded("import-illegal");
    let source = TestDir::new("import-illegal-src");
    let path = repo(&source);

    let id = import_id(&preview(&daemon, &path).await);
    assert_rejected(
        &commit_as(&daemon, &owner(), &id, 1).await,
        IssueCode::RevisionConflict,
    );
    assert_eq!(state(&daemon, &id), "previewed");
    assert_accepted(&stage(&daemon, &id).await);
    assert_rejected(
        &stage_as(&daemon, &owner(), &id, 2, None).await,
        IssueCode::RevisionConflict,
    );
    let copy = commit(&daemon, &id).await.result.expect("copy");
    assert_rejected(
        &commit_as(&daemon, &owner(), &id, 3).await,
        IssueCode::RevisionConflict,
    );
    assert_rejected(
        &cancel_as(&daemon, &owner(), &id, 3).await,
        IssueCode::RevisionConflict,
    );
    assert_eq!(state(&daemon, &id), "committed");

    assert_accepted(&remove(&daemon, &copy).await);
    assert_rejected(
        &remove_as(&daemon, &owner(), Some(copy), 4).await,
        IssueCode::NotFound,
    );
    assert_rejected(&stage(&daemon, "import-missing").await, IssueCode::NotFound);
    assert_rejected(
        &remove_as(&daemon, &owner(), None, 0).await,
        IssueCode::InvalidArgument,
    );
    shutdown(daemon);
}

#[tokio::test]
async fn stale_expected_revisions_are_refused_for_every_transition() {
    let (_dir, daemon) = seeded("import-stale");
    let source = TestDir::new("import-stale-src");
    let path = repo(&source);

    let cancelled = import_id(&preview(&daemon, &path).await);
    assert_rejected(
        &cancel_as(&daemon, &owner(), &cancelled, 0).await,
        IssueCode::RevisionConflict,
    );
    assert_eq!(state(&daemon, &cancelled), "previewed");

    let id = import_id(&preview(&daemon, &path).await);
    assert_rejected(
        &stage_as(&daemon, &owner(), &id, 0, None).await,
        IssueCode::RevisionConflict,
    );
    assert_rejected(
        &stage_as(&daemon, &owner(), &id, 2, None).await,
        IssueCode::RevisionConflict,
    );
    assert_eq!(state(&daemon, &id), "previewed");
    assert_accepted(&stage(&daemon, &id).await);
    assert_rejected(
        &commit_as(&daemon, &owner(), &id, 1).await,
        IssueCode::RevisionConflict,
    );
    assert_eq!(state(&daemon, &id), "staged");
    let copy = commit(&daemon, &id).await.result.expect("copy");
    assert_rejected(
        &remove_as(&daemon, &owner(), Some(copy.clone()), 2).await,
        IssueCode::RevisionConflict,
    );
    assert_eq!(state(&daemon, &id), "committed");
    assert_eq!(projects_at(&daemon, &path), vec![copy.id]);
    shutdown(daemon);
}

#[tokio::test]
async fn remove_never_deletes_a_project_the_import_did_not_create() {
    let (_dir, daemon) = seeded("import-dup");
    let source = TestDir::new("import-dup-src");
    let path = repo(&source);

    let (_, original) = import_repo(&daemon, &path).await;

    let skipped = import_id(&preview(&daemon, &path).await);
    assert_accepted(
        &stage_as(
            &daemon,
            &owner(),
            &skipped,
            1,
            Some(v1::DuplicatePolicy::Skip),
        )
        .await,
    );
    let receipt = commit(&daemon, &skipped).await;
    assert_accepted(&receipt);
    assert_eq!(
        receipt.result.expect("manifest").kind,
        "imports",
        "skip creates no copy"
    );
    assert_eq!(projects_at(&daemon, &path), vec![original.id.clone()]);

    let both = import_id(&preview(&daemon, &path).await);
    assert_accepted(
        &stage_as(
            &daemon,
            &owner(),
            &both,
            1,
            Some(v1::DuplicatePolicy::KeepBoth),
        )
        .await,
    );
    let second = commit(&daemon, &both).await.result.expect("second copy");
    assert_eq!(projects_at(&daemon, &path).len(), 2);

    assert_accepted(&remove(&daemon, &second).await);
    assert_eq!(projects_at(&daemon, &path), vec![original.id.clone()]);
    assert_eq!(
        bound_root(&daemon, &original.id).as_deref(),
        Some(path.as_str())
    );
    shutdown(daemon);
}

#[tokio::test]
async fn remove_is_blocked_while_a_mission_lives_in_the_imported_project() {
    let (_dir, daemon) = seeded("import-mission");
    let source = TestDir::new("import-mission-src");
    let path = repo(&source);
    let (id, copy) = import_repo(&daemon, &path).await;
    assert_accepted(&create_mission(&daemon, &copy.id).await);

    assert_rejected(&remove(&daemon, &copy).await, IssueCode::GateBlocked);
    assert_eq!(state(&daemon, &id), "committed");
    assert_eq!(projects_at(&daemon, &path), vec![copy.id]);
    shutdown(daemon);
}

#[tokio::test]
async fn remove_refuses_once_the_destination_was_rebound() {
    let (_dir, daemon) = seeded("import-rebound");
    let source = TestDir::new("import-rebound-src");
    let path = repo(&source);
    let other = TestDir::new("import-rebound-other");
    let other_path = repo(&other);
    let (id, copy) = import_repo(&daemon, &path).await;

    assert_accepted(&set_project_repo(&daemon, &copy.id, &other_path).await);
    assert_rejected(&remove(&daemon, &copy).await, IssueCode::GateBlocked);
    assert_eq!(state(&daemon, &id), "committed");
    assert!(
        project(&daemon, &copy.id).is_some(),
        "the rebound project stays"
    );
    assert_eq!(
        bound_root(&daemon, &copy.id).as_deref(),
        Some(other_path.as_str())
    );
    shutdown(daemon);
}

#[cfg(unix)]
#[tokio::test]
async fn preview_rejects_sources_outside_strict_containment() {
    let (dir, daemon) = seeded("import-contain");
    let source = TestDir::new("import-contain-src");
    let path = repo(&source);
    let outside = TestDir::new("import-contain-outside");
    std::fs::write(outside.path().join("secret"), "x").expect("outside file");

    let invalid = IssueCode::InvalidArgument;
    assert_rejected(&preview(&daemon, "relative/repo").await, invalid);
    assert_rejected(&preview(&daemon, "").await, invalid);
    assert_rejected(&preview(&daemon, &format!("{path}/src/..")).await, invalid);
    assert_rejected(&preview(&daemon, &canonical(dir.path())).await, invalid);
    std::fs::create_dir_all(dir.path().join("nested/.git")).expect("nested state dir repo");
    assert_rejected(
        &preview(&daemon, &canonical(&dir.path().join("nested"))).await,
        invalid,
    );
    assert_rejected(
        &preview(&daemon, &format!("{path}/missing")).await,
        IssueCode::NotFound,
    );
    assert_rejected(&preview(&daemon, &format!("{path}/src")).await, invalid);
    assert_rejected(
        &preview_as(&daemon, &owner(), "tarball", &path).await,
        invalid,
    );

    let link_root = TestDir::new("import-contain-link");
    let linked = link_root.path().join("repo-link");
    std::os::unix::fs::symlink(&path, &linked).expect("root symlink");
    assert_rejected(&preview(&daemon, &linked.to_string_lossy()).await, invalid);

    make_repo(&link_root.path().join("real/repo"));
    std::os::unix::fs::symlink(
        link_root.path().join("real"),
        link_root.path().join("parent-link"),
    )
    .expect("ancestor symlink");
    let through_ancestor = link_root.path().join("parent-link/repo");
    assert_rejected(
        &preview(&daemon, &through_ancestor.to_string_lossy()).await,
        invalid,
    );

    let bin = source.path().join(".venv/bin");
    std::fs::create_dir_all(&bin).expect("venv");
    std::os::unix::fs::symlink(outside.path().join("secret"), bin.join("python"))
        .expect("external symlink");
    assert_accepted(&preview(&daemon, &path).await);

    assert_eq!(imports(&daemon), 1, "rejected previews persist no rows");
    shutdown(daemon);
}

#[tokio::test]
async fn stage_and_commit_refuse_a_source_removed_or_replaced_since_preview() {
    let (_dir, daemon) = seeded("import-fence");
    let parent = TestDir::new("import-fence-src");
    let root = parent.path().join("repo");
    let path = make_repo(&root);

    let replaced = import_id(&preview(&daemon, &path).await);
    std::fs::rename(&root, parent.path().join("moved")).expect("move away");
    make_repo(&root);
    assert_rejected(
        &stage(&daemon, &replaced).await,
        IssueCode::RevisionConflict,
    );
    assert_eq!(state(&daemon, &replaced), "previewed");

    let removed = import_id(&preview(&daemon, &path).await);
    assert_accepted(&stage(&daemon, &removed).await);
    std::fs::remove_dir_all(&root).expect("remove source");
    assert_rejected(
        &commit(&daemon, &removed).await,
        IssueCode::RevisionConflict,
    );
    assert_eq!(state(&daemon, &removed), "staged");
    assert!(projects_at(&daemon, &path).is_empty());

    make_repo(&root);
    let edited_tree = import_id(&preview(&daemon, &path).await);
    assert_accepted(&stage(&daemon, &edited_tree).await);
    std::fs::write(root.join("added.rs"), "// new").expect("tree change");
    assert_accepted(&commit(&daemon, &edited_tree).await);
    assert_eq!(projects_at(&daemon, &path).len(), 1);

    let session = parent.path().join("session.jsonl");
    std::fs::write(&session, "{\"role\":\"user\",\"content\":\"one\"}\n").expect("session");
    let edited = import_id(&preview_as(&daemon, &owner(), "session", &canonical(&session)).await);
    assert_accepted(&stage(&daemon, &edited).await);
    std::fs::write(&session, "{\"role\":\"user\",\"content\":\"two\"}\n").expect("rewrite");
    assert_rejected(&commit(&daemon, &edited).await, IssueCode::RevisionConflict);
    shutdown(daemon);
}

#[tokio::test]
async fn committed_repo_is_bound_where_docs_and_launches_resolve_it() {
    let (dir, daemon) = seeded("import-bind");
    let source = TestDir::new("import-bind-src");
    let path = repo(&source);
    let (_, copy) = import_repo(&daemon, &path).await;

    assert_eq!(
        bound_root(&daemon, &copy.id).as_deref(),
        Some(path.as_str())
    );
    let workspace = project(&daemon, &copy.id)
        .and_then(|p| p.workspace_ref)
        .expect("workspace");
    assert_eq!(
        (workspace.kind.as_str(), workspace.id.as_str()),
        ("repo_binding", path.as_str())
    );

    let agent = mission_root(&daemon, &create_mission(&daemon, &copy.id).await);
    let resolver = WorkspaceResolver::new([])
        .expect("resolver")
        .with_state_dir(dir.path());
    let cwd = daemon
        .read(|s| resolver.resolve_agent(s, &agent))
        .expect("launch cwd");
    assert_eq!(cwd, Path::new(&path));

    let unguarded = WorkspaceResolver::new([]).expect("resolver");
    assert!(
        daemon.read(|s| unguarded.resolve_agent(s, &agent)).is_err(),
        "no state dir fails closed"
    );
    shutdown(daemon);
}

#[cfg(unix)]
#[tokio::test]
async fn launch_refuses_a_bound_root_swapped_for_an_escaping_symlink() {
    let (dir, daemon) = seeded("import-swap");
    let parent = TestDir::new("import-swap-src");
    let root = parent.path().join("repo");
    let path = make_repo(&root);
    let (_, copy) = import_repo(&daemon, &path).await;
    let agent = mission_root(&daemon, &create_mission(&daemon, &copy.id).await);
    let resolver = WorkspaceResolver::new([])
        .expect("resolver")
        .with_state_dir(dir.path());

    let elsewhere = TestDir::new("import-swap-elsewhere");
    repo(&elsewhere);
    std::fs::rename(&root, parent.path().join("old")).expect("move away");
    std::os::unix::fs::symlink(elsewhere.path(), &root).expect("swap in symlink");
    assert!(
        daemon.read(|s| resolver.resolve_agent(s, &agent)).is_err(),
        "escaping symlink"
    );

    std::fs::remove_file(&root).expect("drop symlink");
    std::os::unix::fs::symlink(dir.path(), &root).expect("symlink to state dir");
    assert!(
        daemon.read(|s| resolver.resolve_agent(s, &agent)).is_err(),
        "state dir"
    );

    std::fs::remove_file(&root).expect("drop symlink");
    assert!(
        daemon.read(|s| resolver.resolve_agent(s, &agent)).is_err(),
        "missing root"
    );
    shutdown(daemon);
}

#[tokio::test]
async fn configured_workspace_id_beats_the_repo_binding_fallback() {
    let (dir, daemon) = seeded("import-configured");
    let source = TestDir::new("import-configured-src");
    let path = repo(&source);
    let configured = TestDir::new("import-configured-ws");
    let (_, copy) = import_repo(&daemon, &path).await;
    let agent = mission_root(&daemon, &create_mission(&daemon, &copy.id).await);

    let resolver = WorkspaceResolver::new([(path.clone(), configured.path().to_path_buf())])
        .expect("resolver")
        .with_state_dir(dir.path());
    let cwd = daemon
        .read(|s| resolver.resolve_agent(s, &agent))
        .expect("configured cwd");
    assert_eq!(
        cwd,
        std::fs::canonicalize(configured.path()).expect("canonical")
    );
    shutdown(daemon);
}

#[tokio::test]
async fn set_project_repo_updates_the_binding_and_the_import_mirror_atomically() {
    let (_dir, daemon) = seeded("import-setrepo");
    let source = TestDir::new("import-setrepo-src");
    let path = repo(&source);
    let other = TestDir::new("import-setrepo-other");
    let other_path = repo(&other);
    let (_, copy) = import_repo(&daemon, &path).await;

    assert_accepted(&set_project_repo(&daemon, &copy.id, &other_path).await);
    assert_eq!(
        bound_root(&daemon, &copy.id).as_deref(),
        Some(other_path.as_str())
    );
    let mirror = project(&daemon, &copy.id)
        .and_then(|p| p.workspace_ref)
        .expect("mirror");
    assert_eq!(
        (mirror.kind.as_str(), mirror.id.as_str()),
        ("repo_binding", other_path.as_str())
    );

    assert_rejected(
        &set_project_repo(&daemon, &copy.id, "/nonexistent/akort").await,
        IssueCode::InvalidArgument,
    );
    assert_eq!(
        bound_root(&daemon, &copy.id).as_deref(),
        Some(other_path.as_str())
    );

    let configured = ids::PROJECT_ATLAS;
    let before = project(&daemon, configured).and_then(|p| p.workspace_ref);
    assert_accepted(&set_project_repo(&daemon, configured, &other_path).await);
    assert_eq!(
        project(&daemon, configured).and_then(|p| p.workspace_ref),
        before,
        "only import mirrors"
    );
    shutdown(daemon);
}

#[tokio::test]
async fn session_import_is_an_inert_visible_transcript_and_creates_no_project() {
    let (_dir, daemon) = seeded("import-session");
    let source = TestDir::new("import-session-src");
    let transcript = source.path().join("session.jsonl");
    std::fs::write(
        &transcript,
        concat!(
            "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"hello\"}}\n",
            "\n",
            "{\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"content\":",
            "[{\"type\":\"text\",\"text\":\"hi there\"},{\"type\":\"tool_use\",\"name\":\"x\"}]}}\n",
            "{\"type\":\"summary\",\"summary\":\"s\"}\n",
        ),
    )
    .expect("transcript");
    let projects = project_count(&daemon);

    let id = import_id(&preview_as(&daemon, &owner(), "session", &canonical(&transcript)).await);
    assert_accepted(&stage(&daemon, &id).await);
    let committed = commit(&daemon, &id).await;
    assert_accepted(&committed);
    let thread = committed.result.clone().expect("thread ref");
    assert_eq!(thread.kind, "threads");
    assert_eq!(
        project_count(&daemon),
        projects,
        "a session import creates no project"
    );

    let texts = daemon
        .transcript_rows(&thread.id)
        .expect("rows")
        .into_iter()
        .map(|item| match item.body {
            Some(v1::transcript_item::Body::Text(text)) => (text.author_role, text.text),
            other => panic!("non-text import item {other:?}"),
        })
        .collect::<Vec<_>>();
    assert_eq!(
        texts,
        vec![
            (
                Some(v1::TranscriptSpeakerRole::TranscriptSpeakerOwner as i32),
                "hello".to_owned()
            ),
            (
                Some(v1::TranscriptSpeakerRole::TranscriptSpeakerAgent as i32),
                "hi there".to_owned()
            ),
        ]
    );
    let addressable = daemon.read(|s| {
        s.rows::<v1::Agent>()
            .values()
            .any(|agent| agent.thread_id == thread.id)
    });
    assert!(
        !addressable,
        "no agent can send, queue, steer or resume the imported thread"
    );

    assert_accepted(&remove_as(&daemon, &owner(), Some(thread.clone()), 3).await);
    let left = daemon.transcript_rows(&thread.id).expect("rows").len();
    assert_eq!(left, 0, "remove undoes the imported transcript");
    assert!(transcript.is_file(), "the source file stays on disk");
    shutdown(daemon);
}

#[tokio::test]
async fn session_preview_rejects_malformed_empty_or_non_file_sources() {
    let (_dir, daemon) = seeded("import-session-bad");
    let source = TestDir::new("import-session-bad-src");
    let malformed = source.path().join("bad.jsonl");
    std::fs::write(
        &malformed,
        "{\"role\":\"user\",\"content\":\"ok\"}\nnot json\n",
    )
    .expect("bad");
    let empty = source.path().join("empty.jsonl");
    std::fs::write(&empty, "{\"type\":\"summary\",\"summary\":\"s\"}\n").expect("empty");

    let session = |path: &Path| canonical(path);
    let invalid = IssueCode::InvalidArgument;
    assert_rejected(
        &preview_as(&daemon, &owner(), "session", &session(&malformed)).await,
        invalid,
    );
    assert_rejected(
        &preview_as(&daemon, &owner(), "session", &session(&empty)).await,
        invalid,
    );
    assert_rejected(
        &preview_as(&daemon, &owner(), "session", &session(source.path())).await,
        invalid,
    );
    assert_eq!(imports(&daemon), 0);
    shutdown(daemon);
}

#[tokio::test]
async fn only_the_creating_actor_can_advance_an_import() {
    let (_dir, daemon) = seeded("import-actor");
    let source = TestDir::new("import-actor-src");
    let path = repo(&source);
    let phone = Actor::owner_with("principal-owner", ids::DEVICE_PHONE);

    let hidden = IssueCode::NotFound;
    let id = import_id(&preview(&daemon, &path).await);
    assert_rejected(&stage_as(&daemon, &phone, &id, 1, None).await, hidden);
    assert_rejected(&cancel_as(&daemon, &phone, &id, 1).await, hidden);
    assert_eq!(state(&daemon, &id), "previewed");
    assert_accepted(&stage(&daemon, &id).await);
    assert_rejected(&commit_as(&daemon, &phone, &id, 2).await, hidden);
    let copy = commit(&daemon, &id).await.result.expect("copy");
    assert_rejected(
        &remove_as(&daemon, &phone, Some(copy.clone()), 3).await,
        hidden,
    );
    assert_eq!(projects_at(&daemon, &path), vec![copy.id]);

    let theirs = import_id(&preview_as(&daemon, &phone, "repo", &path).await);
    assert_rejected(&stage(&daemon, &theirs).await, hidden);
    assert_accepted(&stage_as(&daemon, &phone, &theirs, 1, None).await);
    shutdown(daemon);
}

#[tokio::test]
async fn another_actors_import_is_indistinguishable_from_a_missing_one() {
    let (_dir, daemon) = seeded("import-hidden");
    let source = TestDir::new("import-hidden-src");
    let path = repo(&source);
    let phone = Actor::owner_with("principal-owner", ids::DEVICE_PHONE);
    let (id, copy) = import_repo(&daemon, &path).await;
    let missing_copy = v1::Ref {
        id: format!("{}-missing", copy.id),
        ..copy.clone()
    };

    let foreign = remove_as(&daemon, &phone, Some(copy.clone()), 3).await;
    let missing = remove_as(&daemon, &phone, Some(missing_copy), 3).await;
    assert_rejected(&missing, IssueCode::NotFound);
    assert_eq!(
        (phase(&foreign), issue(&foreign)),
        (phase(&missing), issue(&missing)),
        "removing another actor's copy reveals nothing a missing copy does not"
    );
    let foreign_stage = stage_as(&daemon, &phone, &id, 3, None).await;
    let missing_stage = stage_as(&daemon, &phone, "import-missing", 3, None).await;
    assert_eq!(
        (phase(&foreign_stage), issue(&foreign_stage)),
        (phase(&missing_stage), issue(&missing_stage)),
    );
    assert_eq!(state(&daemon, &id), "committed");
    assert_eq!(projects_at(&daemon, &path), vec![copy.id]);
    shutdown(daemon);
}

#[tokio::test]
async fn upsert_project_refuses_the_import_only_repo_binding_kind() {
    let (_dir, daemon) = seeded("import-forge-create");
    let forged = TestDir::new("import-forge-create-src");
    let path = repo(&forged);
    let projects = project_count(&daemon);
    let receipt = daemon
        .submit(
            &owner(),
            v1::UpsertProjectRequest {
                meta: meta_as(&owner(), 0),
                name: "forged".into(),
                workspace_ref: Some(v1::Ref {
                    kind: "repo_binding".into(),
                    id: path.clone(),
                    ..Default::default()
                }),
                settings: None,
            },
        )
        .await
        .expect("upsert project transport");
    assert_rejected(&receipt, IssueCode::InvalidArgument);
    assert_eq!(project_count(&daemon), projects);
    assert!(projects_at(&daemon, &path).is_empty());
    shutdown(daemon);
}

#[tokio::test]
async fn a_forged_repo_binding_mirror_never_launches_in_the_forged_path() {
    let (dir, daemon) = seeded("import-forge-launch");
    let source = TestDir::new("import-forge-launch-src");
    let path = repo(&source);
    let forged = TestDir::new("import-forge-launch-forged");
    let forged_path = repo(&forged);
    let (_, copy) = import_repo(&daemon, &path).await;
    let agent = mission_root(&daemon, &create_mission(&daemon, &copy.id).await);
    let resolver = WorkspaceResolver::new([])
        .expect("resolver")
        .with_state_dir(dir.path());
    assert_eq!(
        daemon.read(|s| resolver.resolve_agent(s, &agent)),
        Ok(Path::new(&path).to_path_buf())
    );

    let (project_id, root) = (copy.id.clone(), forged_path.clone());
    daemon
        .host(move |tx| {
            let mut project = tx
                .get::<v1::Project>(&project_id)
                .cloned()
                .expect("project");
            project.workspace_ref.as_mut().expect("workspace").id = root;
            tx.put(project);
            Ok(())
        })
        .await
        .expect("host")
        .expect("forge the mirror");
    assert!(
        daemon.read(|s| resolver.resolve_agent(s, &agent)).is_err(),
        "a mirror that disagrees with the stored binding fails closed"
    );

    let unbound = copy.id.clone();
    daemon
        .host(move |tx| {
            tx.sql()
                .execute(
                    "DELETE FROM project_repo_bindings WHERE project_id = ?1",
                    [&unbound],
                )
                .expect("unbind");
            Ok(())
        })
        .await
        .expect("host")
        .expect("drop the binding");
    assert!(
        daemon.read(|s| resolver.resolve_agent(s, &agent)).is_err(),
        "a repo_binding mirror with no stored binding fails closed"
    );
    shutdown(daemon);
}

fn phone_request<T>(value: T) -> tonic::Request<T> {
    let mut request = tonic::Request::new(value);
    request.metadata_mut().insert(
        akort_daemon_runtime::server::DEVICE_HEADER,
        tonic::metadata::MetadataValue::from_static(ids::DEVICE_PHONE),
    );
    request.metadata_mut().insert(
        akort_daemon_runtime::server::CREDENTIAL_HEADER,
        tonic::metadata::MetadataValue::from_static(ids::DEVICE_PHONE_CREDENTIAL),
    );
    request
}

#[tokio::test]
async fn list_imports_and_items_are_scoped_to_the_creating_actor_or_the_owner() {
    let (_dir, daemon) = seeded("import-list");
    let source = TestDir::new("import-list-src");
    let path = repo(&source);
    let phone = Actor::owner_with("principal-owner", ids::DEVICE_PHONE);
    let service = AkortService::new(daemon.clone());

    let mine = import_id(&preview(&daemon, &path).await);
    let theirs = import_id(&preview_as(&daemon, &phone, "repo", &path).await);

    let owner_rows = service
        .list_imports(owner_request(&daemon, v1::ListImportsRequest::default()))
        .await
        .expect("owner list")
        .into_inner()
        .rows;
    let mut owner_ids: Vec<_> = owner_rows
        .iter()
        .map(|m| m.r#ref.clone().expect("ref").id)
        .collect();
    owner_ids.sort();
    let mut expected = vec![mine.clone(), theirs.clone()];
    expected.sort();
    assert_eq!(owner_ids, expected, "the owner sees every import");
    let previewed = owner_rows
        .iter()
        .find(|m| m.r#ref.as_ref().is_some_and(|r| r.id == mine))
        .expect("mine");
    assert_eq!(previewed.status, Some(v1::ImportStatus::Previewed as i32));
    assert_eq!(previewed.item_count, 1);

    let phone_rows = service
        .list_imports(phone_request(v1::ListImportsRequest::default()))
        .await
        .expect("phone list")
        .into_inner()
        .rows;
    let phone_ids: Vec<_> = phone_rows
        .iter()
        .map(|m| m.r#ref.clone().expect("ref").id)
        .collect();
    assert_eq!(
        phone_ids,
        vec![theirs.clone()],
        "a device sees only its own imports"
    );

    let items = service
        .list_import_items(owner_request(
            &daemon,
            v1::ListImportItemsRequest {
                manifest_ref: manifest(&mine),
                ..Default::default()
            },
        ))
        .await
        .expect("owner items")
        .into_inner()
        .rows;
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].source_path, path);

    let hidden = service
        .list_import_items(phone_request(v1::ListImportItemsRequest {
            manifest_ref: manifest(&mine),
            ..Default::default()
        }))
        .await;
    assert!(
        hidden
            .as_ref()
            .map(|r| r.get_ref().rows.is_empty())
            .unwrap_or(true),
        "a device cannot read another actor's import items: {hidden:?}"
    );
    shutdown(daemon);
}

async fn mint_agent_for_import(
    daemon: &AkortDaemon,
    agent_id: &str,
    role: &str,
    mission: &str,
) -> (Actor, String) {
    let pin = daemon.read(|s| s.get::<v1::Pin>(agent_id).map(|p| p.generation));
    let pin = match pin {
        Some(pin_gen) => pin_gen,
        None => {
            let aid = agent_id.to_owned();
            daemon
                .host(move |tx| {
                    tx.put(v1::Pin {
                        agent_id: aid,
                        generation: 1,
                        ..Default::default()
                    });
                    Ok(())
                })
                .await
                .expect("host")
                .expect("pin");
            1
        }
    };
    let owner_epoch = daemon.read(|s| {
        s.internal
            .missions
            .get(mission)
            .expect("mission")
            .owner_epoch
    });
    let minted = akort_daemon_mcp::mcp::McpTokenAuthority::new()
        .expect("authority")
        .mint_agent_token(
            daemon,
            akort_daemon_mcp::mcp::MintTokenSpec {
                agent_id: agent_id.into(),
                role_key: role.into(),
                mission_id: mission.into(),
                owner_epoch,
                pin_generation: pin,
            },
        )
        .await
        .expect("mint token");
    let actor = Actor::agent(
        minted.token_id.clone(),
        agent_id,
        role,
        mission,
        owner_epoch,
        pin,
    );
    (actor, minted.bearer.to_string())
}

fn bearer_request<T>(bearer: &str, value: T) -> tonic::Request<T> {
    let mut request = tonic::Request::new(value);
    request.metadata_mut().insert(
        akort_daemon_runtime::server::CREDENTIAL_HEADER,
        bearer.parse().expect("credential header"),
    );
    request
}

fn transcript_window(thread_id: Option<&str>) -> Option<v1::Window> {
    Some(v1::Window {
        target: Some(v1::Target {
            thread_id: thread_id.map(str::to_owned),
            ..local()
        }),
        page: Some(v1::PageRequest {
            page_size: 200,
            page_token: String::new(),
        }),
        ..Default::default()
    })
}

async fn preview_with_mission(
    daemon: &AkortDaemon,
    actor: &Actor,
    kind: &str,
    path: &str,
    mission_id: Option<&str>,
) -> v1::Receipt {
    daemon
        .submit(
            actor,
            v1::PreviewImportRequest {
                meta: Some(v1::CommandMeta {
                    client_request_id: rid(),
                    target: Some(v1::Target {
                        mission_id: mission_id.map(str::to_owned),
                        ..local()
                    }),
                    expected_revision: 0,
                    device_id: actor.device.clone(),
                }),
                source_ref: Some(v1::Ref {
                    kind: kind.into(),
                    id: path.into(),
                    ..Default::default()
                }),
            },
        )
        .await
        .expect("preview transport")
}

#[tokio::test]
async fn session_import_scrubs_secrets_before_persisting() {
    let (_dir, daemon) = seeded("import-scrub");
    let source = TestDir::new("import-scrub-src");
    let transcript = source.path().join("secrets.jsonl");
    let akort_bearer = "akort-agent:tok123:deadbeefcafebabe";
    let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJ1c2VyIn0.signature123456";
    let openai_key = "sk-ant-api03-secretvalue1234567890";
    let gh_pat = "ghp_abcdefghijklmnopqrstuvwxyz123456";
    let url_pass = "supersecretpass";
    let pem_body = "MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSj";
    std::fs::write(
        &transcript,
        format!(
            concat!(
                "{{\"role\":\"user\",\"content\":\"keep this line {akort} Authorization: Bearer {jwt}\"}}\n",
                "{{\"role\":\"assistant\",\"content\":\"keys {openai} {gh} https://alice:{pass}@git.example.com/repo.git\\n-----BEGIN PRIVATE KEY-----\\n{pem}\\n-----END PRIVATE KEY-----\"}}\n",
            ),
            akort = akort_bearer,
            jwt = jwt,
            openai = openai_key,
            gh = gh_pat,
            pass = url_pass,
            pem = pem_body,
        ),
    )
    .expect("write secrets");

    let id = import_id(&preview_as(&daemon, &owner(), "session", &canonical(&transcript)).await);
    assert_accepted(&stage(&daemon, &id).await);
    let committed = commit(&daemon, &id).await;
    assert_accepted(&committed);
    let thread = committed.result.expect("thread ref");

    let combined: String = daemon
        .transcript_rows(&thread.id)
        .expect("rows")
        .into_iter()
        .filter_map(|item| match item.body {
            Some(v1::transcript_item::Body::Text(text)) => Some(text.text),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");

    assert!(combined.contains("keep this line"), "{combined}");
    assert!(combined.contains("[redacted]"), "{combined}");
    for secret in [akort_bearer, jwt, openai_key, gh_pat, url_pass, pem_body] {
        assert!(
            !combined.contains(secret),
            "secret {secret:?} leaked into imported transcript: {combined}"
        );
    }
    shutdown(daemon);
}

#[tokio::test]
async fn imported_session_stays_out_of_host_wide_visibility_until_scrubbed_and_scoped() {
    let (_dir, daemon) = seeded("import-visibility");
    let source = TestDir::new("import-visibility-src");
    let transcript = source.path().join("session.jsonl");
    std::fs::write(
        &transcript,
        "{\"role\":\"user\",\"content\":\"private session note\"}\n",
    )
    .expect("write session");
    let session_path = canonical(&transcript);
    let phone = Actor::owner_with("principal-owner", ids::DEVICE_PHONE);
    let service = AkortService::new(daemon.clone());

    // 1. Owner imports an unscoped session (creator="owner", mission=None).
    let owner_import = import_id(&preview_as(&daemon, &owner(), "session", &session_path).await);
    assert_accepted(&stage(&daemon, &owner_import).await);
    let owner_thread = commit(&daemon, &owner_import)
        .await
        .result
        .expect("thread ref");

    // Host-wide ListTranscript as phone (different principal) must NOT see owner's imported thread.
    let phone_host_wide = service
        .list_transcript(phone_request(v1::ListTranscriptRequest {
            window: transcript_window(None),
            ..Default::default()
        }))
        .await
        .expect("phone list_transcript")
        .into_inner()
        .rows;
    assert!(
        phone_host_wide
            .iter()
            .all(|item| item.thread_id != owner_thread.id),
        "another device must not see owner's imported session in host-wide transcript listing"
    );

    // Direct ListTranscript targeting owner's imported thread as phone must be PermissionDenied.
    let phone_direct = service
        .list_transcript(phone_request(v1::ListTranscriptRequest {
            window: transcript_window(Some(&owner_thread.id)),
            ..Default::default()
        }))
        .await;
    assert_eq!(
        phone_direct.expect_err("phone direct denied").code(),
        tonic::Code::PermissionDenied
    );

    // Owner sees its own scrubbed imported session.
    let owner_direct = service
        .list_transcript(owner_request(
            &daemon,
            v1::ListTranscriptRequest {
                window: transcript_window(Some(&owner_thread.id)),
                ..Default::default()
            },
        ))
        .await
        .expect("owner direct")
        .into_inner()
        .rows;
    assert_eq!(owner_direct.len(), 1);

    // 2. Phone imports its own session -> phone sees its own, owner sees scrubbed import.
    let phone_import = import_id(&preview_as(&daemon, &phone, "session", &session_path).await);
    assert_accepted(
        &stage_as(
            &daemon,
            &phone,
            &phone_import,
            1,
            Some(v1::DuplicatePolicy::KeepBoth),
        )
        .await,
    );
    let phone_thread = commit_as(&daemon, &phone, &phone_import, 2)
        .await
        .result
        .expect("phone thread");
    let phone_own = service
        .list_transcript(phone_request(v1::ListTranscriptRequest {
            window: transcript_window(Some(&phone_thread.id)),
            ..Default::default()
        }))
        .await
        .expect("phone sees own import")
        .into_inner()
        .rows;
    assert_eq!(phone_own.len(), 1);

    // 3. Mission-scoped session import: only same-mission agents with SubtreeRead can see it.
    assert_rejected(
        &preview_with_mission(
            &daemon,
            &owner(),
            "session",
            &session_path,
            Some("mission-nonexistent"),
        )
        .await,
        IssueCode::NotFound,
    );
    let scoped_id = import_id(
        &preview_with_mission(
            &daemon,
            &owner(),
            "session",
            &session_path,
            Some(ids::MISSION_LIVE),
        )
        .await,
    );
    assert_accepted(
        &stage_as(
            &daemon,
            &owner(),
            &scoped_id,
            1,
            Some(v1::DuplicatePolicy::KeepBoth),
        )
        .await,
    );
    let scoped_thread = commit(&daemon, &scoped_id)
        .await
        .result
        .expect("scoped thread");

    let (_, live_root_bearer) = mint_agent_for_import(
        &daemon,
        ids::AGENT_COORDINATOR,
        "coordinator",
        ids::MISSION_LIVE,
    )
    .await;
    let (_, live_worker_bearer) = mint_agent_for_import(
        &daemon,
        ids::AGENT_OFFLINE_SUITE,
        "worker",
        ids::MISSION_LIVE,
    )
    .await;
    let (_, search_root_bearer) =
        mint_agent_for_import(&daemon, "agent-sr-root", "coordinator", ids::MISSION_SEARCH).await;

    // Live root (SubtreeRead + same mission) sees the mission-scoped import, NOT the unscoped one.
    let live_root_rows = service
        .list_transcript(bearer_request(
            &live_root_bearer,
            v1::ListTranscriptRequest {
                window: transcript_window(Some(&scoped_thread.id)),
                ..Default::default()
            },
        ))
        .await
        .expect("same-mission root sees mission-scoped import")
        .into_inner()
        .rows;
    assert_eq!(live_root_rows.len(), 1);

    let live_root_unscoped = service
        .list_transcript(bearer_request(
            &live_root_bearer,
            v1::ListTranscriptRequest {
                window: transcript_window(Some(&owner_thread.id)),
                ..Default::default()
            },
        ))
        .await;
    assert_eq!(
        live_root_unscoped
            .expect_err("unscoped denied for agent")
            .code(),
        tonic::Code::PermissionDenied
    );

    // Same-mission implementer without SubtreeRead is denied.
    let worker_denied = service
        .list_transcript(bearer_request(
            &live_worker_bearer,
            v1::ListTranscriptRequest {
                window: transcript_window(Some(&scoped_thread.id)),
                ..Default::default()
            },
        ))
        .await;
    assert_eq!(
        worker_denied
            .expect_err("implementer lacks SubtreeRead")
            .code(),
        tonic::Code::PermissionDenied
    );

    // Cross-mission root is denied both directly and host-wide.
    let cross_direct = service
        .list_transcript(bearer_request(
            &search_root_bearer,
            v1::ListTranscriptRequest {
                window: transcript_window(Some(&scoped_thread.id)),
                ..Default::default()
            },
        ))
        .await;
    assert_eq!(
        cross_direct.expect_err("cross-mission denied").code(),
        tonic::Code::PermissionDenied
    );
    let cross_host_wide = service
        .list_transcript(bearer_request(
            &search_root_bearer,
            v1::ListTranscriptRequest {
                window: transcript_window(None),
                ..Default::default()
            },
        ))
        .await
        .expect("cross host-wide")
        .into_inner()
        .rows;
    assert!(
        cross_host_wide
            .iter()
            .all(|item| !item.thread_id.starts_with("import-")),
        "foreign mission must see zero imported rows"
    );

    // 4. Unscrubbed / legacy import-* row stays out of host-wide visibility for everyone.
    daemon
        .host(|tx| {
            let item_ref = tx.make_ref("transcript", "tx-legacy-import", 1);
            tx.put(v1::TranscriptItem {
                r#ref: Some(item_ref),
                thread_id: "import-legacy-unscrubbed".into(),
                turn_id: "turn-legacy".into(),
                ordinal: 1,
                body: Some(v1::transcript_item::Body::Text(v1::TextSegment {
                    author_id: "import:legacy-unscrubbed".into(),
                    text: "raw unscrubbed secret".into(),
                    ..Default::default()
                })),
                ..Default::default()
            });
            Ok(())
        })
        .await
        .expect("host")
        .expect("seed legacy row");

    let owner_all = service
        .list_transcript(owner_request(
            &daemon,
            v1::ListTranscriptRequest {
                window: transcript_window(None),
                ..Default::default()
            },
        ))
        .await
        .expect("owner list_transcript")
        .into_inner()
        .rows;
    assert!(
        owner_all
            .iter()
            .all(|item| item.thread_id != "import-legacy-unscrubbed"),
        "unscrubbed/unscoped imported row must stay out of host-wide transcript visibility"
    );

    shutdown(daemon);
}

#[tokio::test]
async fn import_list_with_cut_returns_rows_and_coherent_sqlite_read_cut() {
    let (_dir, daemon) = seeded("import-list-cut");
    let source = TestDir::new("import-list-cut-src");
    let path = repo(&source);
    let phone = Actor::device("principal-owner", ids::DEVICE_PHONE);

    let mine = import_id(&preview(&daemon, &path).await);
    let theirs = import_id(
        &preview_as(
            &daemon,
            &Actor::owner_with("principal-owner", ids::DEVICE_PHONE),
            "repo",
            &path,
        )
        .await,
    );
    let expected_head = daemon.head();
    let expected_env = daemon.environment_id().to_owned();
    let expected_epoch = daemon.stream_epoch().to_owned();

    // 1. Works in autocommit mode (`query_ledger`).
    let (owner_rows, owner_cut) = daemon
        .query_ledger(|sql| akort_daemon_import::import::list_manifests_with_cut(sql, None))
        .await
        .expect("owner list_manifests_with_cut");
    assert_eq!(owner_cut.env, expected_env);
    assert_eq!(owner_cut.epoch, expected_epoch);
    assert_eq!(owner_cut.head, expected_head);
    let owner_ids: Vec<String> = owner_rows.into_iter().map(|(id, _)| id).collect();
    let mut expected_ids = vec![mine.clone(), theirs.clone()];
    expected_ids.sort();
    assert_eq!(owner_ids, expected_ids);

    // 2. Works inside an already-open SQLite read transaction (`read_state_and_sql_authorized`, `read_sql_authorized`).
    let mine_for_tx = mine.clone();
    let (items, item_cut) = daemon
        .read_state_and_sql_authorized(
            &owner(),
            akort_daemon_authz::authz::ReadScope::HostAdmin,
            move |_state, sql| {
                akort_daemon_import::import::list_items_with_cut(sql, &mine_for_tx, None)
            },
        )
        .await
        .expect("owner list_items_with_cut inside tx");
    assert_eq!(item_cut.env, expected_env);
    assert_eq!(item_cut.epoch, expected_epoch);
    assert_eq!(item_cut.head, expected_head);
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].1.source_path, path);

    // 3. Creator scoping still holds for paired devices.
    let phone_principal = phone.principal.clone();
    let (phone_rows, phone_cut) = daemon
        .read_sql_authorized(
            &phone,
            akort_daemon_authz::authz::ReadScope::HostAdmin,
            move |sql| {
                akort_daemon_import::import::list_manifests_with_cut(sql, Some(&phone_principal))
            },
        )
        .await
        .expect("phone list_manifests_with_cut");
    assert_eq!(phone_cut.head, expected_head);
    assert_eq!(
        phone_rows.into_iter().map(|(id, _)| id).collect::<Vec<_>>(),
        vec![theirs]
    );

    let mine_hidden = mine.clone();
    let phone_principal = phone.principal.clone();
    let (hidden_items, _) = daemon
        .read_sql_authorized(
            &phone,
            akort_daemon_authz::authz::ReadScope::HostAdmin,
            move |sql| {
                akort_daemon_import::import::list_items_with_cut(
                    sql,
                    &mine_hidden,
                    Some(&phone_principal),
                )
            },
        )
        .await
        .expect("phone list_items_with_cut hidden");
    assert!(hidden_items.is_empty());

    shutdown(daemon);
}

#[tokio::test]
async fn session_import_scrubs_env_assignments_and_structured_password_fields() {
    let (_dir, daemon) = seeded("import-scrub-kv");
    let source = TestDir::new("import-scrub-kv-src");
    let transcript = source.path().join("kv-secrets.jsonl");
    let assigned_api_key = "sk-proj-assigned1234567890";
    let env_password = "opaque-env-password-99";
    let quoted_secret = "quoted secret phrase 42";
    let json_password = "opaque-json-password-88";
    let json_token = "opaque-json-token-77";
    let yaml_password = "opaque-yaml-password-66";
    let header_key = "opaque-header-key-55";
    let cli_pass = "opaque-cli-pass-44";
    std::fs::write(
        &transcript,
        format!(
            concat!(
                "{{\"role\":\"user\",\"content\":\"export API_KEY={api} DB_PASSWORD={envp} MY_SECRET=\\\"{qsec}\\\" --password {clip} count=42\"}}\n",
                "{{\"role\":\"assistant\",\"content\":\"{{\\\"password\\\": \\\"{jp}\\\", \\\"access_token\\\": \\\"{jt}\\\", \\\"name\\\": \\\"safe-label\\\"}}\\npassword: {yp}\\nX-Api-Key: {hk}\"}}\n",
            ),
            api = assigned_api_key,
            envp = env_password,
            qsec = quoted_secret,
            clip = cli_pass,
            jp = json_password,
            jt = json_token,
            yp = yaml_password,
            hk = header_key,
        ),
    )
    .expect("write kv secrets");

    let id = import_id(&preview_as(&daemon, &owner(), "session", &canonical(&transcript)).await);
    assert_accepted(&stage(&daemon, &id).await);
    let committed = commit(&daemon, &id).await;
    assert_accepted(&committed);
    let thread = committed.result.expect("thread ref");

    let combined: String = daemon
        .transcript_rows(&thread.id)
        .expect("rows")
        .into_iter()
        .filter_map(|item| match item.body {
            Some(v1::transcript_item::Body::Text(text)) => Some(text.text),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");

    assert!(
        combined.contains("count=42"),
        "non-secret assignment stays: {combined}"
    );
    assert!(
        combined.contains("safe-label"),
        "non-secret field stays: {combined}"
    );
    for secret in [
        assigned_api_key,
        env_password,
        quoted_secret,
        cli_pass,
        json_password,
        json_token,
        yaml_password,
        header_key,
    ] {
        assert!(
            !combined.contains(secret),
            "credential {secret:?} survived scrubbing: {combined}"
        );
    }
    shutdown(daemon);
}

#[tokio::test]
async fn session_import_scrubs_multiline_json_password_and_keeps_unparseable_sensitive_text_private()
 {
    let (_dir, daemon) = seeded("import-scrub-multiline");
    let source = TestDir::new("import-scrub-multiline-src");
    let service = AkortService::new(daemon.clone());

    // 1. Valid multiline JSON with value on the next line must be scrubbed and remain visible.
    let multiline = source.path().join("multiline.jsonl");
    let multiline_secret = "opaque-multiline-json-secret-42";
    std::fs::write(
        &multiline,
        format!(
            "{{\"role\":\"user\",\"content\":\"{{\\n  \\\"password\\\":\\n    \\\"{multiline_secret}\\\",\\n  \\\"label\\\": \\\"visible-ok\\\"\\n}}\"}}\n"
        ),
    )
    .expect("write multiline");

    let id = import_id(&preview_as(&daemon, &owner(), "session", &canonical(&multiline)).await);
    assert_accepted(&stage(&daemon, &id).await);
    let committed = commit(&daemon, &id).await;
    assert_accepted(&committed);
    let thread = committed.result.expect("thread ref");

    let owner_rows = service
        .list_transcript(owner_request(
            &daemon,
            v1::ListTranscriptRequest {
                window: transcript_window(Some(&thread.id)),
                ..Default::default()
            },
        ))
        .await
        .expect("owner sees fully scrubbed multiline json")
        .into_inner()
        .rows;
    assert_eq!(owner_rows.len(), 1);
    let text = match owner_rows[0].body.as_ref() {
        Some(v1::transcript_item::Body::Text(seg)) => seg.text.as_str(),
        other => panic!("expected text segment: {other:?}"),
    };
    assert!(
        !text.contains(multiline_secret),
        "multiline JSON password survived scrubbing: {text}"
    );
    assert!(text.contains("visible-ok"), "non-secret preserved: {text}");

    // 2. Unparseable / truncated sensitive JSON value cannot prove full scrub -> stays private.
    let truncated = source.path().join("truncated.jsonl");
    let truncated_secret = "opaque-truncated-secret-99";
    std::fs::write(
        &truncated,
        format!(
            "{{\"role\":\"user\",\"content\":\"{{\\\"password\\\": \\\"{truncated_secret}\"}}\n"
        ),
    )
    .expect("write truncated");

    let tid = import_id(&preview_as(&daemon, &owner(), "session", &canonical(&truncated)).await);
    assert_accepted(
        &stage_as(
            &daemon,
            &owner(),
            &tid,
            1,
            Some(v1::DuplicatePolicy::KeepBoth),
        )
        .await,
    );
    let trunc_committed = commit(&daemon, &tid).await;
    assert_accepted(&trunc_committed);
    let trunc_thread = trunc_committed.result.expect("truncated thread ref");

    // Stored text is still redacted, AND scrub status is false so transcript stays hidden from visibility.
    let stored = daemon
        .transcript_rows(&trunc_thread.id)
        .expect("rows")
        .into_iter()
        .next()
        .expect("stored truncated row");
    let Some(v1::transcript_item::Body::Text(seg)) = stored.body.as_ref() else {
        panic!("expected text body");
    };
    assert!(
        !seg.text.contains(truncated_secret),
        "truncated secret must still be redacted in storage: {}",
        seg.text
    );
    let parsed_scope = akort_daemon_kernel::import_scope::parse_imported_author(&seg.author_id)
        .expect("import scope metadata");
    assert!(
        !parsed_scope.scrubbed,
        "truncated sensitive value must not be marked fully scrubbed"
    );

    let hidden_rows = service
        .list_transcript(owner_request(
            &daemon,
            v1::ListTranscriptRequest {
                window: transcript_window(None),
                ..Default::default()
            },
        ))
        .await
        .expect("owner list_transcript")
        .into_inner()
        .rows;
    assert!(
        hidden_rows
            .iter()
            .all(|item| item.thread_id != trunc_thread.id),
        "import with unverified scrub status must stay out of host-wide transcript visibility"
    );

    shutdown(daemon);
}

#[tokio::test]
async fn session_import_yaml_empty_key_does_not_skip_sibling_password_and_indented_block_fails_closed()
 {
    let (_dir, daemon) = seeded("import-scrub-yaml");
    let source = TestDir::new("import-scrub-yaml-src");
    let service = AkortService::new(daemon.clone());

    // 1. Empty YAML key followed by sibling `password: secret-value` must NOT swallow `password:`.
    let sibling = source.path().join("yaml-sibling.jsonl");
    let sibling_secret = "opaque-yaml-sibling-secret-77";
    std::fs::write(
        &sibling,
        format!(
            "{{\"role\":\"user\",\"content\":\"api_key:\\npassword: {sibling_secret}\\nlabel: ok\"}}\n"
        ),
    )
    .expect("write yaml sibling");

    let id = import_id(&preview_as(&daemon, &owner(), "session", &canonical(&sibling)).await);
    assert_accepted(&stage(&daemon, &id).await);
    let committed = commit(&daemon, &id).await;
    assert_accepted(&committed);
    let thread = committed.result.expect("sibling thread ref");

    let owner_rows = service
        .list_transcript(owner_request(
            &daemon,
            v1::ListTranscriptRequest {
                window: transcript_window(Some(&thread.id)),
                ..Default::default()
            },
        ))
        .await
        .expect("owner sees scrubbed sibling yaml")
        .into_inner()
        .rows;
    assert_eq!(owner_rows.len(), 1);
    let text = match owner_rows[0].body.as_ref() {
        Some(v1::transcript_item::Body::Text(seg)) => seg.text.as_str(),
        other => panic!("expected text segment: {other:?}"),
    };
    assert!(
        !text.contains(sibling_secret),
        "sibling YAML password survived scrubbing: {text}"
    );
    assert!(
        text.contains("password: [redacted]"),
        "password key must remain intact with redacted value: {text}"
    );
    assert!(text.contains("label: ok"), "non-secret line stays: {text}");

    // 2. Indented multiline YAML block under a sensitive key fails closed (scrubbed = false -> private).
    let block = source.path().join("yaml-block.jsonl");
    let block_secret = "opaque-yaml-indented-secret-88";
    std::fs::write(
        &block,
        format!("{{\"role\":\"user\",\"content\":\"api_key:\\n  {block_secret}\"}}\n"),
    )
    .expect("write yaml block");

    let bid = import_id(&preview_as(&daemon, &owner(), "session", &canonical(&block)).await);
    assert_accepted(
        &stage_as(
            &daemon,
            &owner(),
            &bid,
            1,
            Some(v1::DuplicatePolicy::KeepBoth),
        )
        .await,
    );
    let block_committed = commit(&daemon, &bid).await;
    assert_accepted(&block_committed);
    let block_thread = block_committed.result.expect("block thread ref");

    let stored = daemon
        .transcript_rows(&block_thread.id)
        .expect("rows")
        .into_iter()
        .next()
        .expect("stored block row");
    let Some(v1::transcript_item::Body::Text(seg)) = stored.body.as_ref() else {
        panic!("expected text body");
    };
    let parsed_scope = akort_daemon_kernel::import_scope::parse_imported_author(&seg.author_id)
        .expect("import scope");
    assert!(
        !parsed_scope.scrubbed,
        "indented multiline YAML sensitive value must fail closed with scrubbed=false"
    );

    let host_wide = service
        .list_transcript(owner_request(
            &daemon,
            v1::ListTranscriptRequest {
                window: transcript_window(None),
                ..Default::default()
            },
        ))
        .await
        .expect("owner list_transcript")
        .into_inner()
        .rows;
    assert!(
        host_wide
            .iter()
            .all(|item| item.thread_id != block_thread.id),
        "indented multiline YAML sensitive import must stay hidden from transcript visibility"
    );

    shutdown(daemon);
}

#[tokio::test]
async fn session_import_quoted_yaml_block_incomplete_redacted_and_inline_comments() {
    let (_dir, daemon) = seeded("import-scrub-yaml-quoted");
    let source = TestDir::new("import-scrub-yaml-quoted-src");
    let service = AkortService::new(daemon.clone());

    // 1. Quoted YAML block scalar (`"password": |\n  secret`) must fail closed without turning
    //    `|` into `[redacted]` and must NOT be visible in transcript reads.
    let quoted_block = source.path().join("quoted-yaml-block.jsonl");
    let block_secret = "opaque-quoted-yaml-block-secret-91";
    std::fs::write(
        &quoted_block,
        format!("{{\"role\":\"user\",\"content\":\"\\\"password\\\": |\\n  {block_secret}\"}}\n"),
    )
    .expect("write quoted yaml block");

    let qid = import_id(&preview_as(&daemon, &owner(), "session", &canonical(&quoted_block)).await);
    assert_accepted(&stage(&daemon, &qid).await);
    let q_thread = commit(&daemon, &qid)
        .await
        .result
        .expect("quoted block thread");

    let q_stored = daemon
        .transcript_rows(&q_thread.id)
        .expect("rows")
        .into_iter()
        .next()
        .expect("stored quoted block row");
    let Some(v1::transcript_item::Body::Text(q_seg)) = q_stored.body.as_ref() else {
        panic!("expected text body");
    };
    assert!(
        !q_seg.text.contains("[redacted]"),
        "block scalar indicator `|` must not be replaced by `[redacted]`: {}",
        q_seg.text
    );
    let q_scope = akort_daemon_kernel::import_scope::parse_imported_author(&q_seg.author_id)
        .expect("import scope");
    assert!(
        !q_scope.scrubbed,
        "quoted YAML block scalar under sensitive key must fail closed with scrubbed=false"
    );
    let q_direct_rows = service
        .list_transcript(owner_request(
            &daemon,
            v1::ListTranscriptRequest {
                window: transcript_window(Some(&q_thread.id)),
                ..Default::default()
            },
        ))
        .await
        .expect("owner direct list_transcript")
        .into_inner()
        .rows;
    assert!(
        q_direct_rows.is_empty(),
        "unscrubbed quoted YAML block must not be visible on direct transcript read: {q_direct_rows:?}"
    );

    // 2. `[redacted]` followed by a deeper-indented continuation or trailing token on the same line
    //    must NOT be accepted as complete redaction.
    let fake_redacted = source.path().join("fake-redacted.jsonl");
    std::fs::write(
        &fake_redacted,
        "{\"role\":\"user\",\"content\":\"\\\"password\\\": [redacted]\\n  sneaky-body-secret\"}\n",
    )
    .expect("write fake redacted");
    let fid =
        import_id(&preview_as(&daemon, &owner(), "session", &canonical(&fake_redacted)).await);
    assert_accepted(
        &stage_as(
            &daemon,
            &owner(),
            &fid,
            1,
            Some(v1::DuplicatePolicy::KeepBoth),
        )
        .await,
    );
    let f_thread = commit(&daemon, &fid)
        .await
        .result
        .expect("fake redacted thread");
    let f_stored = daemon
        .transcript_rows(&f_thread.id)
        .expect("rows")
        .into_iter()
        .next()
        .expect("stored fake redacted row");
    let Some(v1::transcript_item::Body::Text(f_seg)) = f_stored.body.as_ref() else {
        panic!("expected text body");
    };
    let f_scope = akort_daemon_kernel::import_scope::parse_imported_author(&f_seg.author_id)
        .expect("import scope");
    assert!(
        !f_scope.scrubbed,
        "`[redacted]` followed by indented continuation must fail closed"
    );

    let trailing_redacted = source.path().join("trailing-redacted.jsonl");
    std::fs::write(
        &trailing_redacted,
        "{\"role\":\"user\",\"content\":\"password: [redacted] trailing-secret-token\"}\n",
    )
    .expect("write trailing redacted");
    let tid =
        import_id(&preview_as(&daemon, &owner(), "session", &canonical(&trailing_redacted)).await);
    assert_accepted(
        &stage_as(
            &daemon,
            &owner(),
            &tid,
            1,
            Some(v1::DuplicatePolicy::KeepBoth),
        )
        .await,
    );
    let t_thread = commit(&daemon, &tid)
        .await
        .result
        .expect("trailing redacted thread");
    let t_stored = daemon
        .transcript_rows(&t_thread.id)
        .expect("rows")
        .into_iter()
        .next()
        .expect("stored trailing redacted row");
    let Some(v1::transcript_item::Body::Text(t_seg)) = t_stored.body.as_ref() else {
        panic!("expected text body");
    };
    let t_scope = akort_daemon_kernel::import_scope::parse_imported_author(&t_seg.author_id)
        .expect("import scope");
    assert!(
        !t_scope.scrubbed,
        "`[redacted]` followed by trailing secret on the same line must fail closed"
    );

    // 3. YAML inline `# comment` handling (F477):
    //    (a) empty key with inline comment followed by sibling password + trailing comment scrubs
    //        cleanly and stays visible.
    let comment_ok = source.path().join("yaml-comment-ok.jsonl");
    let inline_secret = "opaque-yaml-inline-comment-secret-55";
    std::fs::write(
        &comment_ok,
        format!(
            "{{\"role\":\"user\",\"content\":\"api_key: # empty key comment\\npassword: {inline_secret} # trailing comment\\nlabel: comment-visible-ok\"}}\n"
        ),
    )
    .expect("write yaml comment ok");
    let cid = import_id(&preview_as(&daemon, &owner(), "session", &canonical(&comment_ok)).await);
    assert_accepted(
        &stage_as(
            &daemon,
            &owner(),
            &cid,
            1,
            Some(v1::DuplicatePolicy::KeepBoth),
        )
        .await,
    );
    let c_thread = commit(&daemon, &cid)
        .await
        .result
        .expect("comment ok thread");
    let c_rows = service
        .list_transcript(owner_request(
            &daemon,
            v1::ListTranscriptRequest {
                window: transcript_window(Some(&c_thread.id)),
                ..Default::default()
            },
        ))
        .await
        .expect("owner sees scrubbed YAML with inline comments")
        .into_inner()
        .rows;
    assert_eq!(c_rows.len(), 1);
    let c_text = match c_rows[0].body.as_ref() {
        Some(v1::transcript_item::Body::Text(seg)) => seg.text.as_str(),
        other => panic!("expected text segment: {other:?}"),
    };
    assert!(
        !c_text.contains(inline_secret),
        "inline YAML password survived scrubbing: {c_text}"
    );
    assert!(
        c_text.contains("api_key: # empty key comment"),
        "inline comment on empty key should be preserved without swallowing sibling: {c_text}"
    );
    assert!(
        c_text.contains("password: [redacted] # trailing comment"),
        "trailing comment after scrubbed password should be preserved: {c_text}"
    );
    assert!(
        c_text.contains("label: comment-visible-ok"),
        "non-secret line stays: {c_text}"
    );

    //    (b) sensitive key with inline comment followed by an indented child fails closed.
    let comment_block = source.path().join("yaml-comment-block.jsonl");
    std::fs::write(
        &comment_block,
        "{\"role\":\"user\",\"content\":\"api_key: # comment before block\\n  indented-after-comment-secret\"}\n",
    )
    .expect("write yaml comment block");
    let cbid =
        import_id(&preview_as(&daemon, &owner(), "session", &canonical(&comment_block)).await);
    assert_accepted(
        &stage_as(
            &daemon,
            &owner(),
            &cbid,
            1,
            Some(v1::DuplicatePolicy::KeepBoth),
        )
        .await,
    );
    let cb_thread = commit(&daemon, &cbid)
        .await
        .result
        .expect("comment block thread");
    let cb_stored = daemon
        .transcript_rows(&cb_thread.id)
        .expect("rows")
        .into_iter()
        .next()
        .expect("stored comment block row");
    let Some(v1::transcript_item::Body::Text(cb_seg)) = cb_stored.body.as_ref() else {
        panic!("expected text body");
    };
    let cb_scope = akort_daemon_kernel::import_scope::parse_imported_author(&cb_seg.author_id)
        .expect("import scope");
    assert!(
        !cb_scope.scrubbed,
        "YAML key with inline comment + indented child must fail closed"
    );

    let host_wide = service
        .list_transcript(owner_request(
            &daemon,
            v1::ListTranscriptRequest {
                window: transcript_window(None),
                ..Default::default()
            },
        ))
        .await
        .expect("owner list_transcript")
        .into_inner()
        .rows;
    for hidden_id in [&q_thread.id, &f_thread.id, &t_thread.id, &cb_thread.id] {
        assert!(
            host_wide.iter().all(|item| item.thread_id != *hidden_id),
            "unscrubbed thread {hidden_id} must stay hidden from host-wide transcript visibility"
        );
    }

    shutdown(daemon);
}

#[tokio::test]
async fn session_import_multiline_json_number_and_yaml_punctuation_never_leak() {
    let (_dir, daemon) = seeded("import-scrub-num-punct");
    let source = TestDir::new("import-scrub-num-punct-src");
    let service = AkortService::new(daemon.clone());

    // 1. Multiline JSON numeric primitive at the same indent (`"password":\n123456`) must be
    //    redacted and remain visible (not mistaken for an empty key + YAML sibling).
    let num_same_indent = source.path().join("json-num-same-indent.jsonl");
    std::fs::write(
        &num_same_indent,
        concat!(
            "{\"role\":\"user\",\"content\":\"\\\"password\\\":\\n123456\"}\n",
            "{\"role\":\"assistant\",\"content\":\"{\\n\\\"password\\\":\\n987654,\\n\\\"label\\\": \\\"num-visible-ok\\\"\\n}\"}\n",
        ),
    )
    .expect("write json num same indent");
    let nid =
        import_id(&preview_as(&daemon, &owner(), "session", &canonical(&num_same_indent)).await);
    assert_accepted(&stage(&daemon, &nid).await);
    let n_thread = commit(&daemon, &nid).await.result.expect("num thread");

    let n_rows = service
        .list_transcript(owner_request(
            &daemon,
            v1::ListTranscriptRequest {
                window: transcript_window(Some(&n_thread.id)),
                ..Default::default()
            },
        ))
        .await
        .expect("owner sees scrubbed multiline JSON numeric credentials")
        .into_inner()
        .rows;
    assert_eq!(n_rows.len(), 2);
    let n_combined: String = n_rows
        .iter()
        .filter_map(|row| match row.body.as_ref() {
            Some(v1::transcript_item::Body::Text(seg)) => Some(seg.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !n_combined.contains("123456"),
        "same-indent multiline JSON number 123456 leaked: {n_combined}"
    );
    assert!(
        !n_combined.contains("987654"),
        "same-indent multiline JSON number 987654 leaked: {n_combined}"
    );
    assert!(
        n_combined.contains("num-visible-ok"),
        "non-secret JSON field stays: {n_combined}"
    );

    // 2. Unquoted YAML plain scalars containing punctuation (`,`, `]`, `;`) must redact the full
    //    scalar through end-of-line (stopping only before ` #` comment), never leaking the tail.
    let yaml_punct = source.path().join("yaml-punct.jsonl");
    std::fs::write(
        &yaml_punct,
        "{\"role\":\"user\",\"content\":\"password: secret,tail-leak\\napi_key: abc]xyz-leak\\ntoken: part1;part2-leak # keep-comment\\nlabel: punct-ok\"}\n",
    )
    .expect("write yaml punct");
    let pid = import_id(&preview_as(&daemon, &owner(), "session", &canonical(&yaml_punct)).await);
    assert_accepted(
        &stage_as(
            &daemon,
            &owner(),
            &pid,
            1,
            Some(v1::DuplicatePolicy::KeepBoth),
        )
        .await,
    );
    let p_thread = commit(&daemon, &pid).await.result.expect("punct thread");

    let p_rows = service
        .list_transcript(owner_request(
            &daemon,
            v1::ListTranscriptRequest {
                window: transcript_window(Some(&p_thread.id)),
                ..Default::default()
            },
        ))
        .await
        .expect("owner sees scrubbed YAML scalars with punctuation")
        .into_inner()
        .rows;
    assert_eq!(p_rows.len(), 1);
    let p_text = match p_rows[0].body.as_ref() {
        Some(v1::transcript_item::Body::Text(seg)) => seg.text.as_str(),
        other => panic!("expected text segment: {other:?}"),
    };
    for secret in ["secret", "tail-leak", "abc]xyz-leak", "part1", "part2-leak"] {
        assert!(
            !p_text.contains(secret),
            "YAML punctuation tail {secret:?} leaked: {p_text}"
        );
    }
    assert!(
        p_text.contains("token: [redacted] # keep-comment"),
        "trailing YAML inline comment should stay after redacting semicolon scalar: {p_text}"
    );
    assert!(p_text.contains("label: punct-ok"), "{p_text}");

    // 3. `password: [redacted],tail-leak` and `"password": [redacted],tail-leak` must NEVER be
    //    accepted as clean `[redacted]` — they fail closed and stay hidden from transcript reads.
    for (idx, content) in [
        "password: [redacted],tail-leak",
        "\\\"password\\\": [redacted],tail-leak",
    ]
    .into_iter()
    .enumerate()
    {
        let path = source.path().join(format!("redacted-comma-{idx}.jsonl"));
        std::fs::write(
            &path,
            format!("{{\"role\":\"user\",\"content\":\"{content}\"}}\n"),
        )
        .expect("write redacted comma");
        let rid = import_id(&preview_as(&daemon, &owner(), "session", &canonical(&path)).await);
        assert_accepted(
            &stage_as(
                &daemon,
                &owner(),
                &rid,
                1,
                Some(v1::DuplicatePolicy::KeepBoth),
            )
            .await,
        );
        let r_thread = commit(&daemon, &rid)
            .await
            .result
            .expect("redacted comma thread");

        let stored = daemon
            .transcript_rows(&r_thread.id)
            .expect("rows")
            .into_iter()
            .next()
            .expect("stored redacted comma row");
        let Some(v1::transcript_item::Body::Text(seg)) = stored.body.as_ref() else {
            panic!("expected text body");
        };
        let scope = akort_daemon_kernel::import_scope::parse_imported_author(&seg.author_id)
            .expect("import scope");
        assert!(
            !scope.scrubbed,
            "`{content}` must fail closed instead of accepting `[redacted],tail-leak` as clean"
        );

        let direct_rows = service
            .list_transcript(owner_request(
                &daemon,
                v1::ListTranscriptRequest {
                    window: transcript_window(Some(&r_thread.id)),
                    ..Default::default()
                },
            ))
            .await
            .expect("direct list_transcript")
            .into_inner()
            .rows;
        assert!(
            direct_rows.is_empty(),
            "unscrubbed `{content}` must not be visible on direct transcript read"
        );

        let host_wide = service
            .list_transcript(owner_request(
                &daemon,
                v1::ListTranscriptRequest {
                    window: transcript_window(None),
                    ..Default::default()
                },
            ))
            .await
            .expect("host-wide list_transcript")
            .into_inner()
            .rows;
        assert!(
            host_wide.iter().all(|item| item.thread_id != r_thread.id),
            "unscrubbed `{content}` must stay hidden from host-wide transcript visibility"
        );
    }

    shutdown(daemon);
}

#[tokio::test]
async fn session_import_quoted_yaml_punctuation_and_json_whitespace_before_delims() {
    let (_dir, daemon) = seeded("import-scrub-json-vs-yaml");
    let source = TestDir::new("import-scrub-json-vs-yaml-src");
    let service = AkortService::new(daemon.clone());

    // 1. Plain YAML scalars under a quoted key (outside any JSON `{ ... }` object) with JSON-like
    //    punctuation must scrub the entire line through EOL and never leak the tail.
    let quoted_yaml = source.path().join("quoted-yaml-punct.jsonl");
    std::fs::write(
        &quoted_yaml,
        concat!(
            "{\"role\":\"user\",\"content\":\"\\\"password\\\": yaml-secret, \\\"other\\\": leaked-val\"}\n",
            "{\"role\":\"assistant\",\"content\":\"\\\"password\\\": brace-secret}tail-leak\"}\n",
        ),
    )
    .expect("write quoted yaml punct");
    let qid = import_id(&preview_as(&daemon, &owner(), "session", &canonical(&quoted_yaml)).await);
    assert_accepted(&stage(&daemon, &qid).await);
    let q_thread = commit(&daemon, &qid)
        .await
        .result
        .expect("quoted yaml thread");

    let q_rows = service
        .list_transcript(owner_request(
            &daemon,
            v1::ListTranscriptRequest {
                window: transcript_window(Some(&q_thread.id)),
                ..Default::default()
            },
        ))
        .await
        .expect("owner sees scrubbed quoted YAML scalars")
        .into_inner()
        .rows;
    assert_eq!(q_rows.len(), 2);
    let q_combined: String = q_rows
        .iter()
        .filter_map(|row| match row.body.as_ref() {
            Some(v1::transcript_item::Body::Text(seg)) => Some(seg.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    for secret in ["yaml-secret", "leaked-val", "brace-secret", "tail-leak"] {
        assert!(
            !q_combined.contains(secret),
            "quoted YAML scalar tail {secret:?} leaked: {q_combined}"
        );
    }

    // 2. Outside a JSON object, `"password": [redacted], "other": 1` must NOT treat `,` as a JSON
    //    terminator — it fails closed and stays hidden from transcript reads.
    let fake_json_comma = source.path().join("quoted-yaml-fake-redacted.jsonl");
    std::fs::write(
        &fake_json_comma,
        "{\"role\":\"user\",\"content\":\"\\\"password\\\": [redacted], \\\"other\\\": 1\"}\n",
    )
    .expect("write fake json comma");
    let fid =
        import_id(&preview_as(&daemon, &owner(), "session", &canonical(&fake_json_comma)).await);
    assert_accepted(
        &stage_as(
            &daemon,
            &owner(),
            &fid,
            1,
            Some(v1::DuplicatePolicy::KeepBoth),
        )
        .await,
    );
    let f_thread = commit(&daemon, &fid)
        .await
        .result
        .expect("fake json comma thread");
    let f_stored = daemon
        .transcript_rows(&f_thread.id)
        .expect("rows")
        .into_iter()
        .next()
        .expect("stored fake json comma row");
    let Some(v1::transcript_item::Body::Text(f_seg)) = f_stored.body.as_ref() else {
        panic!("expected text body");
    };
    let f_scope = akort_daemon_kernel::import_scope::parse_imported_author(&f_seg.author_id)
        .expect("import scope");
    assert!(
        !f_scope.scrubbed,
        "YAML quoted key with `[redacted],` outside JSON object must fail closed"
    );

    // 3. Valid JSON with whitespace before `,` and `}` (F492): numeric credential is scrubbed
    //    without eating adjacent fields (`"visible": "keep-me"` stays intact).
    let json_ws = source.path().join("json-ws-delim.jsonl");
    std::fs::write(
        &json_ws,
        concat!(
            "{\"role\":\"user\",\"content\":\"{\\\"password\\\": 123456 , \\\"visible\\\": \\\"keep-me\\\"}\"}\n",
            "{\"role\":\"assistant\",\"content\":\"{\\\"password\\\": 654321 }\"}\n",
        ),
    )
    .expect("write json ws delim");
    let jid = import_id(&preview_as(&daemon, &owner(), "session", &canonical(&json_ws)).await);
    assert_accepted(
        &stage_as(
            &daemon,
            &owner(),
            &jid,
            1,
            Some(v1::DuplicatePolicy::KeepBoth),
        )
        .await,
    );
    let j_thread = commit(&daemon, &jid).await.result.expect("json ws thread");
    let j_rows = service
        .list_transcript(owner_request(
            &daemon,
            v1::ListTranscriptRequest {
                window: transcript_window(Some(&j_thread.id)),
                ..Default::default()
            },
        ))
        .await
        .expect("owner sees scrubbed JSON with whitespace before delimiters")
        .into_inner()
        .rows;
    assert_eq!(j_rows.len(), 2);
    let j_first = match j_rows[0].body.as_ref() {
        Some(v1::transcript_item::Body::Text(seg)) => seg.text.as_str(),
        other => panic!("expected text segment: {other:?}"),
    };
    let j_first_val: serde_json::Value =
        serde_json::from_str(j_first).expect("scrubbed JSON row 0 must remain valid JSON");
    assert_eq!(j_first_val["password"], "[redacted]");
    assert_eq!(
        j_first_val["visible"], "keep-me",
        "whitespace before `,` must not eat adjacent JSON field (F492): {j_first}"
    );
    assert!(!j_first.contains("123456"), "123456 leaked: {j_first}");

    let j_second = match j_rows[1].body.as_ref() {
        Some(v1::transcript_item::Body::Text(seg)) => seg.text.as_str(),
        other => panic!("expected text segment: {other:?}"),
    };
    let j_second_val: serde_json::Value =
        serde_json::from_str(j_second).expect("scrubbed JSON row 1 must remain valid JSON");
    assert_eq!(j_second_val["password"], "[redacted]");
    assert!(!j_second.contains("654321"), "654321 leaked: {j_second}");

    // 4. Malformed unquoted non-primitive inside `{ ... }` fails `serde_json`, still redacts the
    //    line in storage, AND fails closed so it stays hidden from transcript visibility.
    let malformed_json = source.path().join("malformed-json-unquoted.jsonl");
    std::fs::write(
        &malformed_json,
        "{\"role\":\"user\",\"content\":\"{\\\"password\\\": bare-secret, \\\"other\\\": \\\"x\\\"}\"}\n",
    )
    .expect("write malformed json");
    let mid =
        import_id(&preview_as(&daemon, &owner(), "session", &canonical(&malformed_json)).await);
    assert_accepted(
        &stage_as(
            &daemon,
            &owner(),
            &mid,
            1,
            Some(v1::DuplicatePolicy::KeepBoth),
        )
        .await,
    );
    let m_thread = commit(&daemon, &mid)
        .await
        .result
        .expect("malformed json thread");
    let m_stored = daemon
        .transcript_rows(&m_thread.id)
        .expect("rows")
        .into_iter()
        .next()
        .expect("stored malformed json row");
    let Some(v1::transcript_item::Body::Text(m_seg)) = m_stored.body.as_ref() else {
        panic!("expected text body");
    };
    assert!(
        !m_seg.text.contains("bare-secret"),
        "malformed unquoted value must be redacted in storage: {}",
        m_seg.text
    );
    assert!(
        !m_seg.text.contains("\"other\""),
        "malformed JSON fallback must scrub the full line through EOL: {}",
        m_seg.text
    );
    let m_scope = akort_daemon_kernel::import_scope::parse_imported_author(&m_seg.author_id)
        .expect("import scope");
    assert!(
        !m_scope.scrubbed,
        "malformed JSON object with sensitive key must fail closed with scrubbed=false"
    );
    let m_direct = service
        .list_transcript(owner_request(
            &daemon,
            v1::ListTranscriptRequest {
                window: transcript_window(Some(&m_thread.id)),
                ..Default::default()
            },
        ))
        .await
        .expect("direct list_transcript")
        .into_inner()
        .rows;
    assert!(
        m_direct.is_empty(),
        "malformed JSON import must stay hidden on direct transcript read"
    );
    let m_host_wide = service
        .list_transcript(owner_request(
            &daemon,
            v1::ListTranscriptRequest {
                window: transcript_window(None),
                ..Default::default()
            },
        ))
        .await
        .expect("host-wide list_transcript")
        .into_inner()
        .rows;
    assert!(
        m_host_wide.iter().all(|item| item.thread_id != m_thread.id),
        "malformed JSON import must stay hidden from host-wide transcript visibility"
    );

    shutdown(daemon);
}

#[tokio::test]
async fn session_import_json_ast_handles_braces_in_comments_and_strings() {
    let (_dir, daemon) = seeded("import-scrub-json-ast");
    let source = TestDir::new("import-scrub-json-ast-src");
    let service = AkortService::new(daemon.clone());

    // 1. A `{` inside a YAML `#` comment must NOT trick a quoted YAML key into JSON delimiter
    //    mode: the full YAML plain scalar must be redacted with zero tail leakage.
    let comment_brace = source.path().join("comment-brace-yaml.jsonl");
    std::fs::write(
        &comment_brace,
        "{\"role\":\"user\",\"content\":\"# {\\n\\\"password\\\": comment-yaml-secret, \\\"other\\\": comment-tail-leak\"}\n",
    )
    .expect("write comment brace");
    let cid =
        import_id(&preview_as(&daemon, &owner(), "session", &canonical(&comment_brace)).await);
    assert_accepted(&stage(&daemon, &cid).await);
    let c_thread = commit(&daemon, &cid)
        .await
        .result
        .expect("comment brace thread");
    let c_rows = service
        .list_transcript(owner_request(
            &daemon,
            v1::ListTranscriptRequest {
                window: transcript_window(Some(&c_thread.id)),
                ..Default::default()
            },
        ))
        .await
        .expect("owner sees scrubbed YAML after comment brace")
        .into_inner()
        .rows;
    assert_eq!(c_rows.len(), 1);
    let c_text = match c_rows[0].body.as_ref() {
        Some(v1::transcript_item::Body::Text(seg)) => seg.text.as_str(),
        other => panic!("expected text segment: {other:?}"),
    };
    for secret in ["comment-yaml-secret", "comment-tail-leak"] {
        assert!(
            !c_text.contains(secret),
            "brace inside YAML comment caused {secret:?} to leak: {c_text}"
        );
    }

    // 2. A `}` inside a valid JSON string value must NOT break JSON mode (both with and without
    //    whitespace before `,`), preserving `"note"` and `"visible"` intact while scrubbing
    //    `"password"`.
    let string_brace = source.path().join("json-string-brace.jsonl");
    std::fs::write(
        &string_brace,
        concat!(
            "{\"role\":\"user\",\"content\":\"{\\\"note\\\": \\\"contains } brace\\\", \\\"password\\\": 123456 , \\\"visible\\\": \\\"keep-me\\\"}\"}\n",
            "{\"role\":\"assistant\",\"content\":\"{\\\"note\\\": \\\"another } brace\\\", \\\"password\\\": 654321,\\\"visible\\\": \\\"keep-tight\\\"}\"}\n",
        ),
    )
    .expect("write json string brace");
    let sid = import_id(&preview_as(&daemon, &owner(), "session", &canonical(&string_brace)).await);
    assert_accepted(
        &stage_as(
            &daemon,
            &owner(),
            &sid,
            1,
            Some(v1::DuplicatePolicy::KeepBoth),
        )
        .await,
    );
    let s_thread = commit(&daemon, &sid)
        .await
        .result
        .expect("string brace thread");
    let s_rows = service
        .list_transcript(owner_request(
            &daemon,
            v1::ListTranscriptRequest {
                window: transcript_window(Some(&s_thread.id)),
                ..Default::default()
            },
        ))
        .await
        .expect("owner sees scrubbed JSON with braces inside string values")
        .into_inner()
        .rows;
    assert_eq!(s_rows.len(), 2);

    let first_text = match s_rows[0].body.as_ref() {
        Some(v1::transcript_item::Body::Text(seg)) => seg.text.as_str(),
        other => panic!("expected text segment: {other:?}"),
    };
    let first_val: serde_json::Value =
        serde_json::from_str(first_text).expect("scrubbed first row must be valid JSON");
    assert_eq!(first_val["note"], "contains } brace");
    assert_eq!(first_val["password"], "[redacted]");
    assert_eq!(first_val["visible"], "keep-me");
    assert!(!first_text.contains("123456"), "{first_text}");

    let second_text = match s_rows[1].body.as_ref() {
        Some(v1::transcript_item::Body::Text(seg)) => seg.text.as_str(),
        other => panic!("expected text segment: {other:?}"),
    };
    let second_val: serde_json::Value =
        serde_json::from_str(second_text).expect("scrubbed second row must be valid JSON");
    assert_eq!(second_val["note"], "another } brace");
    assert_eq!(second_val["password"], "[redacted]");
    assert_eq!(second_val["visible"], "keep-tight");
    assert!(!second_text.contains("654321"), "{second_text}");

    // 3. Inline `#` before a valid JSON object (e.g. `note #1 {"\u0070assword": "..."}`) must
    //    still parse via `serde_json` and scrub JSON-escaped keys, AND standalone YAML/fallback
    //    quoted keys with `\uXXXX` escapes (`"\u0070assword": "..."`) must also be decoded and
    //    redacted.
    let escaped_keys = source.path().join("escaped-keys.jsonl");
    std::fs::write(
        &escaped_keys,
        concat!(
            "{\"role\":\"user\",\"content\":\"note #1 {\\\"\\\\u0070assword\\\": \\\"escaped-inline-secret-99\\\"}\"}\n",
            "{\"role\":\"assistant\",\"content\":\"\\\"\\\\u0070assword\\\": \\\"escaped-yaml-secret-88\\\"\"}\n",
        ),
    )
    .expect("write escaped keys");
    let eid = import_id(&preview_as(&daemon, &owner(), "session", &canonical(&escaped_keys)).await);
    assert_accepted(
        &stage_as(
            &daemon,
            &owner(),
            &eid,
            1,
            Some(v1::DuplicatePolicy::KeepBoth),
        )
        .await,
    );
    let e_thread = commit(&daemon, &eid)
        .await
        .result
        .expect("escaped keys thread");
    let e_rows = service
        .list_transcript(owner_request(
            &daemon,
            v1::ListTranscriptRequest {
                window: transcript_window(Some(&e_thread.id)),
                ..Default::default()
            },
        ))
        .await
        .expect("owner sees scrubbed escaped-key credentials")
        .into_inner()
        .rows;
    assert_eq!(e_rows.len(), 2);
    let e_first = match e_rows[0].body.as_ref() {
        Some(v1::transcript_item::Body::Text(seg)) => seg.text.as_str(),
        other => panic!("expected text segment: {other:?}"),
    };
    assert!(
        !e_first.contains("escaped-inline-secret-99"),
        "JSON object after inline `#` with escaped key leaked: {e_first}"
    );
    assert!(e_first.contains("note #1 "), "{e_first}");

    let e_second = match e_rows[1].body.as_ref() {
        Some(v1::transcript_item::Body::Text(seg)) => seg.text.as_str(),
        other => panic!("expected text segment: {other:?}"),
    };
    assert!(
        !e_second.contains("escaped-yaml-secret-88"),
        "fallback quoted key with `\\u0070` escape leaked: {e_second}"
    );
    assert!(e_second.contains("[redacted]"), "{e_second}");

    shutdown(daemon);
}

fn disposition_of(item: &v1::ImportItem) -> v1::ImportItemDisposition {
    v1::ImportItemDisposition::try_from(item.disposition.expect("disposition")).expect("known")
}

fn import_items(daemon: &AkortDaemon, id: &str) -> Vec<v1::ImportItem> {
    let conn = rusqlite::Connection::open_with_flags(daemon.database_path(), ledger())
        .expect("open ledger");
    let (items, _) =
        akort_daemon_import::import::list_items_with_cut(&conn, id, None).expect("items");
    items.into_iter().map(|(_, item)| item).collect()
}

fn dispositions(
    daemon: &AkortDaemon,
    id: &str,
) -> std::collections::BTreeMap<String, v1::ImportItemDisposition> {
    import_items(daemon, id)
        .iter()
        .map(|item| (item.source_path.clone(), disposition_of(item)))
        .collect()
}

fn thread_texts(daemon: &AkortDaemon, thread: &str) -> Vec<String> {
    daemon
        .transcript_rows(thread)
        .expect("rows")
        .into_iter()
        .map(|item| match item.body {
            Some(v1::transcript_item::Body::Text(text)) => text.text,
            other => panic!("non-text import item {other:?}"),
        })
        .collect()
}

fn source_kind_column(daemon: &AkortDaemon, id: &str) -> String {
    let conn = rusqlite::Connection::open_with_flags(daemon.database_path(), ledger())
        .expect("open ledger");
    conn.query_row(
        "SELECT source_kind FROM import_sessions WHERE import_id = ?1",
        [id],
        |row| row.get(0),
    )
    .expect("import row")
}

async fn manifest_of(daemon: &Arc<AkortDaemon>, id: &str) -> v1::ImportManifest {
    AkortService::new(daemon.clone())
        .list_imports(owner_request(daemon, v1::ListImportsRequest::default()))
        .await
        .expect("list imports")
        .into_inner()
        .rows
        .into_iter()
        .find(|m| m.r#ref.as_ref().is_some_and(|r| r.id == id))
        .expect("manifest")
}

/// Preview, stage (with `policy`) and commit as the owner; returns the import id and the commit receipt.
async fn import_snapshot(
    daemon: &AkortDaemon,
    kind: &str,
    path: &str,
    policy: Option<v1::DuplicatePolicy>,
) -> (String, v1::Receipt) {
    let id = import_id(&preview_as(daemon, &owner(), kind, path).await);
    assert_accepted(&stage_as(daemon, &owner(), &id, 1, policy).await);
    let committed = commit(daemon, &id).await;
    (id, committed)
}

/// Every file and directory under `root` with its bytes and mtime, to prove a scan never mutated the source.
fn tree_state(
    root: &Path,
) -> std::collections::BTreeMap<std::path::PathBuf, (Vec<u8>, std::time::SystemTime)> {
    let mut out = std::collections::BTreeMap::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let meta = std::fs::symlink_metadata(&dir).expect("meta");
        out.insert(dir.clone(), (Vec::new(), meta.modified().expect("mtime")));
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries {
            let path = entry.expect("entry").path();
            let meta = std::fs::symlink_metadata(&path).expect("meta");
            if meta.is_dir() {
                stack.push(path);
            } else {
                let bytes = std::fs::read(&path).unwrap_or_default();
                out.insert(path, (bytes, meta.modified().expect("mtime")));
            }
        }
    }
    out
}

fn assert_live_wal_source_untouched(
    root: &Path,
    before: &std::collections::BTreeMap<std::path::PathBuf, (Vec<u8>, std::time::SystemTime)>,
) {
    let after = tree_state(root);
    let before_keys: Vec<_> = before.keys().collect();
    let after_keys: Vec<_> = after.keys().collect();
    assert_eq!(
        after_keys, before_keys,
        "live WAL migration must create zero new files or sidecars"
    );
    for (path, before_entry) in before {
        if path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.ends_with("-shm"))
        {
            continue;
        }
        assert_eq!(
            after.get(path),
            Some(before_entry),
            "source file {} must stay byte- and mtime-identical",
            path.display()
        );
    }
}

fn bump_mtime(path: &Path) {
    let file = std::fs::File::open(path).expect("open for touch");
    let later = std::fs::metadata(path)
        .expect("meta")
        .modified()
        .expect("mtime")
        + std::time::Duration::from_secs(7);
    file.set_modified(later).expect("touch");
}

const T3_SCHEMA: &str = "
CREATE TABLE projection_projects (project_id TEXT PRIMARY KEY, title TEXT, workspace_root TEXT, deleted_at TEXT);
CREATE TABLE projection_threads (thread_id TEXT PRIMARY KEY, project_id TEXT, title TEXT, model TEXT, branch TEXT,
  latest_turn_id TEXT, created_at TEXT, updated_at TEXT, deleted_at TEXT);
CREATE TABLE projection_thread_messages (message_id TEXT PRIMARY KEY, thread_id TEXT, turn_id TEXT, role TEXT, text TEXT,
  is_streaming INTEGER, created_at TEXT, updated_at TEXT);
CREATE TABLE projection_thread_sessions (thread_id TEXT PRIMARY KEY, status TEXT, active_turn_id TEXT);
CREATE TABLE orchestration_v2_projection_threads (thread_id TEXT PRIMARY KEY, project_id TEXT, title TEXT,
  default_provider TEXT, created_at TEXT, updated_at TEXT, archived_at TEXT, deleted_at TEXT, payload_json TEXT);
CREATE TABLE orchestration_v2_projection_messages (message_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, run_id TEXT,
  node_id TEXT, role TEXT NOT NULL, streaming INTEGER NOT NULL, created_at TEXT NOT NULL, updated_at TEXT NOT NULL,
  payload_json TEXT NOT NULL);
CREATE TABLE orchestration_v2_projection_runs (run_id TEXT, thread_id TEXT, status TEXT, completed_at TEXT);
CREATE TABLE orchestration_v2_projection_provider_sessions (thread_id TEXT, status TEXT);
CREATE INDEX idx_projection_thread_messages_thread_created_id
  ON projection_thread_messages(thread_id, created_at, message_id);
CREATE INDEX orchestration_v2_projection_messages_thread_created_idx
  ON orchestration_v2_projection_messages(thread_id, created_at, message_id);
CREATE INDEX orchestration_v2_projection_provider_sessions_thread_idx
  ON orchestration_v2_projection_provider_sessions(thread_id);
";

const T3_SECRET: &str = "sk-ant-api03-t3snapshotsecret123456";
const UNSCRUBBED_PLACEHOLDER: &str =
    "[Content redacted during migration due to unparsed sensitive text]";

fn mission_root_id(daemon: &AkortDaemon, mission_id: &str) -> String {
    daemon.read(|s| {
        s.get::<v1::Mission>(mission_id)
            .expect("mission")
            .root_id
            .clone()
    })
}

fn mission_thread_texts(daemon: &AkortDaemon, mission_id: &str) -> Vec<String> {
    let root_id = mission_root_id(daemon, mission_id);
    thread_texts(daemon, &format!("thread-{root_id}"))
}

fn all_import_mission_texts(daemon: &AkortDaemon, import_id: &str) -> Vec<String> {
    let mut out = Vec::new();
    for item in import_items(daemon, import_id) {
        if let Some(copy) = item.copy_ref
            && copy.kind == "missions"
        {
            out.extend(mission_thread_texts(daemon, &copy.id));
        }
    }
    out
}

fn meta_value(daemon: &AkortDaemon, key: &str) -> Option<String> {
    let conn = rusqlite::Connection::open_with_flags(daemon.database_path(), ledger())
        .expect("open ledger");
    conn.query_row("SELECT value FROM meta WHERE key = ?1", [key], |row| {
        row.get(0)
    })
    .ok()
}

async fn stage_selected(
    daemon: &AkortDaemon,
    actor: &Actor,
    id: &str,
    rev: u64,
    policy: Option<v1::DuplicatePolicy>,
    selected_item_ids: Vec<String>,
) -> v1::Receipt {
    daemon
        .submit(
            actor,
            v1::StageImportRequest {
                meta: meta_as(actor, rev),
                manifest_ref: manifest(id),
                duplicate_policy: policy.map(|p| p as i32),
                selected_item_ids,
            },
        )
        .await
        .expect("stage transport")
}

async fn stage_and_send_message(
    daemon: &AkortDaemon,
    mission_id: &str,
    agent_id: &str,
    thread_id: &str,
    body: &str,
) -> v1::Receipt {
    let env_id = daemon.environment_id().to_owned();
    let target = v1::Target {
        environment_id: env_id,
        mission_id: Some(mission_id.to_owned()),
        thread_id: Some(thread_id.to_owned()),
        entity_id: Some(agent_id.to_owned()),
        ..Default::default()
    };
    let actor = owner();
    let bytes = body.as_bytes();
    let stage = daemon
        .submit(
            &actor,
            v1::StageBatchRequest {
                meta: Some(v1::CommandMeta {
                    client_request_id: rid(),
                    device_id: actor.device.clone(),
                    target: Some(target.clone()),
                    ..Default::default()
                }),
                batch_id: format!("batch-{}", uuid::Uuid::now_v7()),
                purpose: Some(v1::StagePurpose::MessageBody as i32),
                ordinal: 0,
                digest: akort_daemon_kernel::staging::digest(bytes),
                chunk: bytes.to_vec(),
                final_chunk: true,
            },
        )
        .await
        .expect("stage message");
    assert_accepted(&stage);
    daemon
        .submit(
            &actor,
            v1::SendRequest {
                meta: Some(v1::CommandMeta {
                    client_request_id: rid(),
                    device_id: actor.device.clone(),
                    target: Some(target),
                    ..Default::default()
                }),
                message_ref: stage.result,
                ..Default::default()
            },
        )
        .await
        .expect("send transport")
}

/// A T3/Umcode `statev2.sqlite` with v1 and v2 projections, deleted/system/streaming shapes and scrubbed/unparseable turns.
fn write_t3_db(path: &Path, wal: bool) {
    let conn = rusqlite::Connection::open(path).expect("create t3 db");
    if wal {
        conn.pragma_update(None, "journal_mode", "WAL")
            .expect("wal");
    }
    conn.execute_batch(T3_SCHEMA).expect("schema");
    conn.execute_batch(&format!(
        "
INSERT INTO projection_projects VALUES ('p1', 'Proj', '/work/p1', NULL);
INSERT INTO projection_threads (thread_id, project_id, title, created_at, updated_at, deleted_at) VALUES
  ('t-ok', 'p1', 'ok', '2026-01-01', '2026-01-01', NULL),
  ('t-live', 'p1', 'live', '2026-01-01', '2026-01-01', NULL),
  ('t-turn', 'p1', 'turn', '2026-01-01', '2026-01-01', NULL),
  ('t-deleted', 'p1', 'gone', '2026-01-01', '2026-01-01', '2026-02-01'),
  ('t-sys', 'p1', 'sys', '2026-01-01', '2026-01-01', '');
INSERT INTO projection_thread_messages VALUES
  ('m2', 't-ok', 'u1', 'assistant', 'v1 answer', 0, '2026-01-01T00:00:02Z', '2026-01-01'),
  ('m1', 't-ok', 'u1', 'user', 'v1 question key {T3_SECRET}', 0, '2026-01-01T00:00:01Z', '2026-01-01'),
  ('m3', 't-live', 'u2', 'user', 'live question', 0, '2026-01-01T00:00:01Z', '2026-01-01'),
  ('m4', 't-turn', 'u3', 'user', 'pending turn question', 0, '2026-01-01T00:00:01Z', '2026-01-01'),
  ('m5', 't-deleted', 'u4', 'user', 'deleted question', 0, '2026-01-01T00:00:01Z', '2026-01-01'),
  ('m6', 't-sys', 'u5', 'system', 'system only', 0, '2026-01-01T00:00:01Z', '2026-01-01');
INSERT INTO projection_thread_sessions VALUES ('t-ok', 'stopped', NULL), ('t-live', 'running', 'u2');
INSERT INTO orchestration_v2_projection_threads (thread_id, project_id, title, created_at, updated_at, payload_json) VALUES
  ('v2-ok', 'p1', 'v2', '2026-01-01', '2026-01-01', '{{}}'),
  ('v2-run', 'p1', 'run', '2026-01-01', '2026-01-01', '{{}}'),
  ('v2-stream', 'p1', 'stream', '2026-01-01', '2026-01-01', '{{}}'),
  ('v2-prov', 'p1', 'prov', '2026-01-01', '2026-01-01', '{{}}'),
  ('v2-bad', 'p1', 'bad', '2026-01-01', '2026-01-01', '{{}}');
INSERT INTO orchestration_v2_projection_messages VALUES
  ('n1', 'v2-ok', 'r1', NULL, 'user', 0, '2026-01-01T00:00:01Z', '2026-01-01', '{{\"role\":\"user\",\"text\":\"v2 question\"}}'),
  ('n2', 'v2-ok', 'r1', NULL, 'assistant', 0, '2026-01-01T00:00:02Z', '2026-01-01', '{{\"role\":\"assistant\",\"text\":\"v2 answer\"}}'),
  ('n3', 'v2-run', 'r2', NULL, 'user', 0, '2026-01-01T00:00:01Z', '2026-01-01', '{{\"text\":\"running question\"}}'),
  ('n4', 'v2-stream', 'r3', NULL, 'assistant', 1, '2026-01-01T00:00:01Z', '2026-01-01', '{{\"text\":\"partial\"}}'),
  ('n5', 'v2-prov', 'r4', NULL, 'user', 0, '2026-01-01T00:00:01Z', '2026-01-01', '{{\"text\":\"provider live\"}}'),
  ('n6', 'v2-bad', 'r5', NULL, 'user', 0, '2026-01-01T00:00:01Z', '2026-01-01', 'malformed payload text'),
  ('n7', 'v2-bad', 'r5', NULL, 'assistant', 0, '2026-01-01T00:00:02Z', '2026-01-01', '{{\"text\":\"{{\\\"password\\\": \\\"unterminated-t3-secret\"}}');
INSERT INTO orchestration_v2_projection_runs VALUES ('r1', 'v2-ok', 'completed', '2026-01-01'),
  ('r2', 'v2-run', 'running', NULL);
INSERT INTO orchestration_v2_projection_provider_sessions VALUES ('v2-ok', 'stopped'), ('v2-prov', 'active');
"
    ))
    .expect("rows");
    drop(conn);
}

fn add_t3_turns(dir: &Path) {
    let conn = rusqlite::Connection::open(dir.join("statev2.sqlite")).expect("open t3 db");
    conn.execute_batch(
        "CREATE TABLE projection_turns (thread_id TEXT, turn_id TEXT, state TEXT);
         INSERT INTO projection_turns VALUES ('t-ok', 'u1', 'completed'), ('t-turn', 'u3', 'pending');",
    )
    .expect("turns");
}

/// A T3 snapshot directory: `statev2.sqlite` plus MCP definitions in `settings.json` and `mcp.json`.
fn t3_snapshot(dir: &Path, wal: bool) -> String {
    write_t3_db(&dir.join("statev2.sqlite"), wal);
    std::fs::write(
        dir.join("settings.json"),
        r#"{"mcpServers":{"t3-stdio":{"command":"npx","args":["-y","gh-mcp"],"env":{"NODE_ENV":"production","GITHUB_TOKEN":"ghp_envleak1234567890"}},"t3-inline-secret":{"command":"npx","args":["-y","gh-mcp","--token","ghp_settingsleak123456789"]}}}"#,
    )
    .expect("settings");
    std::fs::write(
        dir.join("mcp.json"),
        r#"{"servers":{"t3-http":{"url":"https://mcp.linear.app/sse","headers":{"Authorization":"Bearer headerleak123456"}},"t3-userinfo":{"url":"https://user:mcppass999@mcp.linear.app/sse"}}}"#,
    )
    .expect("mcp");
    canonical(dir)
}

fn sidecars(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .expect("dir")
        .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains("-wal") || name.contains("-shm") || name.contains("-journal"))
        .collect();
    names.sort();
    names
}

#[tokio::test]
async fn t3_code_snapshot_imports_quiesced_threads_and_inert_mcp_without_touching_the_source() {
    import_t3_snapshot(false).await;
}

#[tokio::test]
async fn t3_code_snapshot_with_a_turns_table_imports_the_same() {
    import_t3_snapshot(true).await;
}

async fn import_t3_snapshot(has_turns_table: bool) {
    let (_dir, daemon) = seeded("import-t3");
    let source = TestDir::new("import-t3-src");
    let root = t3_snapshot(source.path(), false);
    if has_turns_table {
        add_t3_turns(source.path());
    }
    let before = tree_state(source.path());

    let id = import_id(&preview_as(&daemon, &owner(), "t3_code", &root).await);
    assert_eq!(source_kind_column(&daemon, &id), "t3_code");
    let manifest = manifest_of(&daemon, &id).await;
    let source_ref = manifest.source_ref.clone().expect("source ref");
    assert_eq!(
        (source_ref.kind.as_str(), source_ref.id.as_str()),
        ("t3_code", root.as_str())
    );
    use v1::ImportItemDisposition::New;
    let expected: std::collections::BTreeMap<String, v1::ImportItemDisposition> = [
        ("project:p1".into(), New),
        ("thread:t-ok".into(), New),
        ("thread:t-live".into(), New),
        ("thread:t-turn".into(), New),
        ("thread:v2-ok".into(), New),
        ("thread:v2-run".into(), New),
        ("thread:v2-prov".into(), New),
        ("thread:v2-bad".into(), New),
        ("mcp:t3-stdio".into(), New),
        ("mcp:t3-http".into(), New),
        (
            "settings:mcp_manual".into(),
            v1::ImportItemDisposition::Skipped,
        ),
    ]
    .into_iter()
    .collect();
    assert_eq!(dispositions(&daemon, &id), expected);
    assert_eq!(manifest.item_count, expected.len() as u64);
    assert_eq!(manifest.duplicate_count, 0);

    assert_accepted(&stage(&daemon, &id).await);
    let committed = commit(&daemon, &id).await;
    assert_accepted(&committed);
    let primary = committed.result.clone().expect("primary mission ref");
    assert_eq!(primary.kind, "missions");

    let items = import_items(&daemon, &id);
    let item_by_path = |path: &str| {
        items
            .iter()
            .find(|i| i.source_path == path)
            .unwrap_or_else(|| panic!("missing item {path}"))
    };
    let proj_copy = item_by_path("project:p1")
        .copy_ref
        .clone()
        .expect("project copy");
    assert_eq!(proj_copy.kind, "projects");
    assert!(project(&daemon, &proj_copy.id).is_some());

    // Servers that are not provably plain are only counted; system-only and streaming-only threads were omitted at preview.
    let manual = item_by_path("settings:mcp_manual");
    assert_eq!(disposition_of(manual), v1::ImportItemDisposition::Skipped);
    assert!(manual.copy_ref.is_none());
    for unnamed in ["t3-inline-secret", "t3-userinfo"] {
        assert!(items.iter().all(|item| !item.source_path.contains(unnamed)));
    }

    let t_ok_mission = item_by_path("thread:t-ok")
        .copy_ref
        .clone()
        .expect("t-ok mission");
    assert_eq!(t_ok_mission.kind, "missions");
    let t_ok_root_id = mission_root_id(&daemon, &t_ok_mission.id);
    let t_ok_agent = daemon.read(|s| {
        s.get::<v1::Agent>(&t_ok_root_id)
            .cloned()
            .expect("root agent")
    });
    assert_eq!(t_ok_agent.state, Some(v1::AgentState::Waiting as i32));
    let t_ok_texts = mission_thread_texts(&daemon, &t_ok_mission.id);
    assert_eq!(t_ok_texts.len(), 2);
    assert!(t_ok_texts[0].contains("v1 question") && t_ok_texts[0].contains("[redacted]"));
    assert_eq!(t_ok_texts[1], "v1 answer");

    let v2_ok_mission = item_by_path("thread:v2-ok")
        .copy_ref
        .clone()
        .expect("v2-ok mission");
    assert_eq!(
        mission_thread_texts(&daemon, &v2_ok_mission.id),
        vec!["v2 question", "v2 answer"]
    );

    let v2_bad_mission = item_by_path("thread:v2-bad")
        .copy_ref
        .clone()
        .expect("v2-bad mission");
    assert_eq!(
        mission_thread_texts(&daemon, &v2_bad_mission.id),
        vec![
            UNSCRUBBED_PLACEHOLDER,
            "1 message could not be read, so not imported."
        ],
        "unparseable sensitive text must fail closed to the redaction placeholder"
    );

    let joined = all_import_mission_texts(&daemon, &id).join("\n");
    for excluded in [
        "deleted question",
        "system only",
        "partial",
        "malformed payload text",
    ] {
        assert!(!joined.contains(excluded), "{excluded} leaked: {joined}");
    }
    for secret in [
        T3_SECRET,
        "unterminated-t3-secret",
        "ghp_settingsleak123456789",
        "ghp_envleak1234567890",
        "mcppass999",
        "headerleak123456",
        "GITHUB_TOKEN",
    ] {
        assert!(!joined.contains(secret), "{secret} leaked: {joined}");
    }

    for (key, expected_transport) in [("t3-stdio", "stdio"), ("t3-http", "streamable_http")] {
        let copy = item_by_path(&format!("mcp:{key}"))
            .copy_ref
            .clone()
            .expect("mcp copy");
        assert_eq!(copy.kind, "mcp_servers");
        let server = daemon.read(|s| s.get::<v1::McpServer>(key).cloned().expect("mcp server"));
        assert_eq!(server.state, Some(v1::McpServerState::Disabled as i32));
        assert_eq!(server.transport_key, expected_transport);
        let raw_cfg = meta_value(&daemon, &format!("mcp_server_config:{key}"))
            .expect("mcp_server_config meta");
        for secret in [
            "ghp_settingsleak123456789",
            "ghp_envleak1234567890",
            "mcppass999",
            "headerleak123456",
            "GITHUB_TOKEN",
            "Authorization",
        ] {
            assert!(
                !raw_cfg.contains(secret),
                "{secret} leaked into {key}: {raw_cfg}"
            );
        }
    }
    assert!(daemon.read(|s| s.get::<v1::McpServer>("t3-inline-secret").is_none()));
    assert!(daemon.read(|s| s.get::<v1::McpServer>("t3-userinfo").is_none()));

    // Re-importing the same snapshot marks previously imported project, threads and MCP servers as Duplicate.
    let re_id = import_id(&preview_as(&daemon, &owner(), "t3_code", &root).await);
    let re_disps = dispositions(&daemon, &re_id);
    assert_eq!(
        re_disps.get("project:p1"),
        Some(&v1::ImportItemDisposition::Duplicate)
    );
    assert_eq!(
        re_disps.get("thread:t-ok"),
        Some(&v1::ImportItemDisposition::Duplicate)
    );
    assert_eq!(
        re_disps.get("mcp:t3-stdio"),
        Some(&v1::ImportItemDisposition::Duplicate)
    );
    assert_eq!(
        re_disps.get("mcp:t3-http"),
        Some(&v1::ImportItemDisposition::Duplicate)
    );
    assert_eq!(
        tree_state(source.path()),
        before,
        "the snapshot's bytes, mtimes and directory entries are untouched"
    );
    shutdown(daemon);
}

#[tokio::test]
async fn t3_code_reads_a_root_or_a_direct_db_path_and_refuses_kind_aliases() {
    let (_dir, daemon) = seeded("import-t3-alias");
    let source = TestDir::new("import-t3-alias-src");
    let root = t3_snapshot(source.path(), false);
    for alias in ["umcode", "t3", "folder"] {
        assert_rejected(
            &preview_as(&daemon, &owner(), alias, &root).await,
            IssueCode::InvalidArgument,
        );
    }
    let id = import_id(&preview_as(&daemon, &owner(), "t3_code", &root).await);
    let manifest = manifest_of(&daemon, &id).await;
    assert_eq!(manifest.source_ref.expect("source").kind, "t3_code");
    assert_accepted(&stage(&daemon, &id).await);
    let db = under(&root, "statev2.sqlite");
    let id = import_id(&preview_as(&daemon, &owner(), "t3_code", &db).await);
    let items = dispositions(&daemon, &id);
    assert_eq!(
        items.get("thread:t-ok"),
        Some(&v1::ImportItemDisposition::New)
    );
    assert!(
        items.keys().all(|path| !path.starts_with("mcp:")),
        "a bare db path reads no sibling config: {items:?}"
    );
    shutdown(daemon);
}

#[tokio::test]
async fn t3_code_reads_older_schema_subsets_and_refuses_unrecognized_databases() {
    let (_dir, daemon) = seeded("import-t3-subset");
    let source = TestDir::new("import-t3-subset-src");
    let old = source.path().join("old");
    std::fs::create_dir_all(&old).expect("old dir");
    let conn = rusqlite::Connection::open(old.join("statev2.sqlite")).expect("old db");
    conn.execute_batch(
        "CREATE TABLE projection_threads (thread_id TEXT PRIMARY KEY, title TEXT);
         CREATE TABLE projection_thread_messages (message_id TEXT PRIMARY KEY, thread_id TEXT, role TEXT, text TEXT,
           created_at TEXT);
         CREATE INDEX idx_projection_thread_messages_thread_created_id
           ON projection_thread_messages(thread_id, created_at, message_id);
         INSERT INTO projection_threads VALUES ('legacy', 'legacy');
         INSERT INTO projection_thread_messages VALUES ('a', 'legacy', 'user', 'old schema question', '1'),
           ('b', 'legacy', 'assistant', 'old schema answer', '2');",
    )
    .expect("old schema");
    drop(conn);
    let root = canonical(&old);
    let (_, committed) = import_snapshot(&daemon, "t3_code", &root, None).await;
    assert_accepted(&committed);
    let mission_ref = committed.result.expect("mission");
    assert_eq!(mission_ref.kind, "missions");
    let texts = mission_thread_texts(&daemon, &mission_ref.id);
    assert_eq!(texts, vec!["old schema question", "old schema answer"]);

    let foreign = source.path().join("foreign");
    std::fs::create_dir_all(&foreign).expect("foreign dir");
    let conn = rusqlite::Connection::open(foreign.join("statev2.sqlite")).expect("foreign db");
    conn.execute_batch("CREATE TABLE notes (body TEXT); INSERT INTO notes VALUES ('x');")
        .expect("foreign schema");
    drop(conn);
    assert_rejected(
        &preview_as(&daemon, &owner(), "t3_code", &canonical(&foreign)).await,
        IssueCode::InvalidArgument,
    );
    let not_sqlite = source.path().join("bogus");
    std::fs::create_dir_all(&not_sqlite).expect("bogus dir");
    std::fs::write(not_sqlite.join("statev2.sqlite"), "not a database").expect("bogus");
    assert_rejected(
        &preview_as(&daemon, &owner(), "t3_code", &canonical(&not_sqlite)).await,
        IssueCode::InvalidArgument,
    );
    shutdown(daemon);
}

#[tokio::test]
async fn t3_code_refuses_unquiesced_wal_copies_and_reads_quiesced_wal_and_delete_copies_read_only()
{
    let (_dir, daemon) = seeded("import-t3-wal");
    let source = TestDir::new("import-t3-wal-src");

    // Live WAL DB with an active writer holding -wal and -shm succeeds read-only without mutating source.
    let live_wal = source.path().join("live-wal");
    std::fs::create_dir_all(&live_wal).expect("dir");
    let live_root = t3_snapshot(&live_wal, true);
    let writer = rusqlite::Connection::open(live_wal.join("statev2.sqlite")).expect("live writer");
    writer
        .execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA wal_autocheckpoint = 0;
             INSERT INTO projection_threads (thread_id, project_id, title, created_at, updated_at, deleted_at)
               VALUES ('t-wal-live', 'p1', 'from active wal', '2026-01-02', '2026-01-02', NULL);
             INSERT INTO projection_thread_messages VALUES
               ('m-wal-1', 't-wal-live', 'uw1', 'user', 'committed in active wal', 0, '2026-01-02T00:00:01Z', '2026-01-02');",
        )
        .expect("active wal write");
    assert!(live_wal.join("statev2.sqlite-wal").is_file());
    assert!(live_wal.join("statev2.sqlite-shm").is_file());
    let live_before = tree_state(&live_wal);
    let (live_id, live_committed) = import_snapshot(&daemon, "t3_code", &live_root, None).await;
    assert_accepted(&live_committed);
    assert_eq!(state(&daemon, &live_id), "committed");
    let live_texts = all_import_mission_texts(&daemon, &live_id).join("\n");
    assert!(
        live_texts.contains("committed in active wal"),
        "active WAL frames must be visible read-only: {live_texts}"
    );
    assert_live_wal_source_untouched(&live_wal, &live_before);
    drop(writer);

    // Crashed WAL (non-empty -wal without -shm) recovers via private temp copy with zero sidecars added to source.
    let crashed_wal = source.path().join("crashed-wal");
    std::fs::create_dir_all(&crashed_wal).expect("dir");
    let crashed_root = t3_snapshot(&crashed_wal, true);
    let crash_src = source.path().join("crashed-wal-build");
    std::fs::create_dir_all(&crash_src).expect("dir");
    t3_snapshot(&crash_src, true);
    let cw = rusqlite::Connection::open(crash_src.join("statev2.sqlite")).expect("cw");
    cw.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA wal_autocheckpoint = 0;
         INSERT INTO projection_threads (thread_id, project_id, title, created_at, updated_at, deleted_at)
           VALUES ('t-crashed-wal', 'p1', 'crashed wal', '2026-01-03', '2026-01-03', NULL);
         INSERT INTO projection_thread_messages VALUES
           ('m-cw-1', 't-crashed-wal', 'uc1', 'user', 'recovered from private wal copy', 0, '2026-01-03T00:00:01Z', '2026-01-03');",
    )
    .expect("cw write");
    std::fs::copy(
        crash_src.join("statev2.sqlite"),
        crashed_wal.join("statev2.sqlite"),
    )
    .expect("copy db");
    std::fs::copy(
        crash_src.join("statev2.sqlite-wal"),
        crashed_wal.join("statev2.sqlite-wal"),
    )
    .expect("copy wal");
    drop(cw);
    assert!(!crashed_wal.join("statev2.sqlite-shm").exists());
    let crashed_before = tree_state(&crashed_wal);
    let (crashed_id, crashed_committed) = import_snapshot(
        &daemon,
        "t3_code",
        &crashed_root,
        Some(v1::DuplicatePolicy::KeepBoth),
    )
    .await;
    assert_accepted(&crashed_committed);
    assert!(
        all_import_mission_texts(&daemon, &crashed_id)
            .join("\n")
            .contains("recovered from private wal copy")
    );
    assert!(
        !crashed_wal.join("statev2.sqlite-shm").exists(),
        "private WAL copy must never create a -shm sidecar in the source directory"
    );
    assert_eq!(tree_state(&crashed_wal), crashed_before);

    // Cold quiesced WAL DBs and DELETE-mode DBs still succeed read-only with zero sidecars created.
    for (name, wal, header) in [
        ("clean-wal", true, [2u8, 2]),
        ("clean-delete", false, [1u8, 1]),
    ] {
        let dir = source.path().join(name);
        std::fs::create_dir_all(&dir).expect("dir");
        let root = t3_snapshot(&dir, wal);
        let bytes = std::fs::read(dir.join("statev2.sqlite")).expect("db");
        assert_eq!(&bytes[18..20], &header, "{name} fixture header");
        assert!(sidecars(&dir).is_empty(), "{name} fixture is quiesced");
        let before = tree_state(&dir);
        let (id, committed) = import_snapshot(
            &daemon,
            "t3_code",
            &root,
            Some(v1::DuplicatePolicy::KeepBoth),
        )
        .await;
        assert_accepted(&committed);
        assert_eq!(state(&daemon, &id), "committed");
        assert!(
            sidecars(&dir).is_empty(),
            "{name}: no -wal/-shm/-journal was created next to the source"
        );
        assert_eq!(
            tree_state(&dir),
            before,
            "{name}: bytes and mtimes untouched"
        );
    }

    let locked = source.path().join("locked");
    std::fs::create_dir_all(&locked).expect("dir");
    let root = t3_snapshot(&locked, false);
    let locker = rusqlite::Connection::open(locked.join("statev2.sqlite")).expect("locker");
    locker
        .execute_batch("BEGIN EXCLUSIVE;")
        .expect("exclusive lock");
    assert_rejected(
        &preview_as(&daemon, &owner(), "t3_code", &root).await,
        IssueCode::InvalidArgument,
    );
    locker.execute_batch("ROLLBACK;").expect("release");
    drop(locker);
    shutdown(daemon);
}

fn claude_line(role: &str, text: &str) -> String {
    serde_json::json!({"type": role, "message": {"role": role, "content": [{"type": "text", "text": text}]}})
        .to_string()
}

/// `~/.claude`-shaped snapshot: two projects, an in-flight/locked session, summary-only file and MCP defs.
fn claude_snapshot(dir: &Path) -> String {
    let p1 = dir.join("projects/-work-app");
    let p2 = dir.join("projects/-work-live");
    std::fs::create_dir_all(&p1).expect("p1");
    std::fs::create_dir_all(&p2).expect("p2");
    std::fs::write(
        p1.join("a.jsonl"),
        format!(
            "{}\n{}\n{}\n",
            claude_line("user", "claude question token=claudeleak123456789"),
            claude_line("assistant", "claude answer"),
            r#"{"type":"summary","summary":"s"}"#
        ),
    )
    .expect("a");
    std::fs::write(
        p1.join("b.jsonl"),
        "{\"role\":\"user\",\"content\":\"legacy shape question\"}\n",
    )
    .expect("b");
    std::fs::write(
        p1.join("c.jsonl"),
        format!(
            "{}\n{}\n",
            claude_line("user", "in flight question"),
            r#"{"type":"assistant","status":"in_progress","message":{"role":"assistant","content":"partial"}}"#
        ),
    )
    .expect("c");
    std::fs::write(
        p1.join("d.jsonl"),
        "{\"type\":\"summary\",\"summary\":\"only\"}\n",
    )
    .expect("d");
    std::fs::write(
        p2.join("e.jsonl"),
        format!("{}\n", claude_line("user", "locked question")),
    )
    .expect("e");
    std::fs::write(p2.join("e.jsonl.lock"), "").expect("lock");
    std::fs::write(
        dir.join(".claude.json"),
        r#"{"mcpServers":{"fs":{"command":"mcp-fs","args":["--api-key","claudemcpleak987654"],"env":{"K":"v"}},"claude-docs":{"command":"mcp-docs","args":["--stdio"],"env":{"NODE_ENV":"production","API_KEY":"secretval999"}}},
            "projects":{"/work/app":{"mcpServers":{"db":{"url":"https://db.example/mcp","headers":{"X-Api-Key":"hdrleak7777777"}}}}}}"#,
    )
    .expect("claude json");
    canonical(dir)
}

#[tokio::test]
async fn claude_code_snapshot_dir_and_single_file_import_inert_scrubbed_transcripts() {
    let (_dir, daemon) = seeded("import-claude");
    let source = TestDir::new("import-claude-src");
    let root = claude_snapshot(source.path());
    let before = tree_state(source.path());
    let p1 = under(&root, "projects/-work-app");
    let id = import_id(&preview_as(&daemon, &owner(), "claude_code", &root).await);
    assert_eq!(source_kind_column(&daemon, &id), "claude_code");
    use v1::ImportItemDisposition::New;
    let expected: std::collections::BTreeMap<String, v1::ImportItemDisposition> = [
        ("thread:projects/-work-app/a.jsonl".into(), New),
        ("thread:projects/-work-app/b.jsonl".into(), New),
        ("thread:projects/-work-app/c.jsonl".into(), New),
        ("thread:projects/-work-live/e.jsonl".into(), New),
        ("mcp:fs".into(), New),
        ("mcp:claude-docs".into(), New),
        ("mcp:db".into(), New),
    ]
    .into_iter()
    .collect();
    assert_eq!(dispositions(&daemon, &id), expected);
    assert_accepted(&stage(&daemon, &id).await);
    let committed = commit(&daemon, &id).await;
    assert_accepted(&committed);
    assert_eq!(committed.result.clone().expect("mission").kind, "missions");

    let joined = all_import_mission_texts(&daemon, &id).join("\n");
    for kept in [
        "claude question",
        "claude answer",
        "legacy shape question",
        "in flight question",
        "locked question",
    ] {
        assert!(joined.contains(kept), "{kept} missing: {joined}");
    }
    for leaked in [
        "claudeleak123456789",
        "claudemcpleak987654",
        "hdrleak7777777",
        "secretval999",
    ] {
        assert!(!joined.contains(leaked), "{leaked} leaked: {joined}");
    }

    // Clean stdio and https MCP servers become Disabled McpServer rows with scrubbed configs; inline --api-key is skipped.
    for (key, transport) in [("claude-docs", "stdio"), ("db", "streamable_http")] {
        let server = daemon.read(|s| s.get::<v1::McpServer>(key).cloned().expect("mcp server"));
        assert_eq!(server.state, Some(v1::McpServerState::Disabled as i32));
        assert_eq!(server.transport_key, transport);
        let cfg = meta_value(&daemon, &format!("mcp_server_config:{key}")).expect("mcp config");
        for secret in ["hdrleak7777777", "secretval999", "X-Api-Key", "API_KEY"] {
            assert!(!cfg.contains(secret), "{secret} leaked into {key}: {cfg}");
        }
    }
    assert!(daemon.read(|s| s.get::<v1::McpServer>("fs").is_none()));
    assert_eq!(tree_state(source.path()), before);

    let single = under(&p1, "a.jsonl");
    assert_rejected(
        &preview_as(&daemon, &owner(), "claude", &single).await,
        IssueCode::InvalidArgument,
    );
    let single_id = import_id(&preview_as(&daemon, &owner(), "claude_code", &single).await);
    let manifest = manifest_of(&daemon, &single_id).await;
    assert_eq!(manifest.source_ref.expect("source").kind, "claude_code");
    assert_eq!(
        dispositions(&daemon, &single_id),
        [("thread:a.jsonl".into(), v1::ImportItemDisposition::New)]
            .into_iter()
            .collect(),
    );
    assert_accepted(&stage(&daemon, &single_id).await);
    let single_committed = commit(&daemon, &single_id).await;
    assert_accepted(&single_committed);
    let single_again = import_id(&preview_as(&daemon, &owner(), "claude_code", &single).await);
    assert_eq!(
        dispositions(&daemon, &single_again),
        [(
            "thread:a.jsonl".into(),
            v1::ImportItemDisposition::Duplicate
        )]
        .into_iter()
        .collect(),
    );
    shutdown(daemon);
}

fn codex_snapshot(dir: &Path) -> String {
    let day = dir.join("sessions/2026/12/01");
    std::fs::create_dir_all(&day).expect("day");
    std::fs::write(
        day.join("rollout-a.jsonl"),
        concat!(
            r#"{"type":"session_meta","payload":{"id":"a","cwd":"/work"}}"#, "\n",
            r#"{"type":"event_msg","payload":{"type":"task_started"}}"#, "\n",
            r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"codex question OPENAI_API_KEY=sk-codexleak1234567890"}]}}"#, "\n",
            r#"{"type":"event_msg","payload":{"type":"user_message","message":"codex question duplicate event"}}"#, "\n",
            r#"{"type":"response_item","payload":{"type":"reasoning","summary":[]}}"#, "\n",
            r#"{"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"codex answer"}]}}"#, "\n",
            r#"{"type":"event_msg","payload":{"type":"task_complete"}}"#, "\n",
        ),
    )
    .expect("a");
    std::fs::write(
        day.join("rollout-b.jsonl"),
        concat!(
            r#"{"type":"event_msg","payload":{"type":"user_message","message":"event only question"}}"#, "\n",
            r#"{"type":"event_msg","payload":{"type":"agent_message","message":"event only answer"}}"#, "\n",
        ),
    )
    .expect("b");
    std::fs::write(
        day.join("rollout-c.jsonl"),
        concat!(
            r#"{"type":"event_msg","payload":{"type":"task_started"}}"#, "\n",
            r#"{"type":"event_msg","payload":{"type":"user_message","message":"executing question"}}"#, "\n",
        ),
    )
    .expect("c");
    std::fs::write(
        day.join("rollout-d.jsonl"),
        r#"{"type":"turn_context","payload":{"cwd":"/work"}}"#,
    )
    .expect("d");
    std::fs::write(
        dir.join("sessions/legacy.jsonl"),
        concat!(
            r#"{"id":"x","timestamp":"t"}"#, "\n",
            r#"{"record_type":"state"}"#, "\n",
            r#"{"role":"user","content":[{"type":"input_text","text":"legacy codex question"}]}"#, "\n",
            r#"{"type":"message","role":"assistant","content":[{"type":"output_text","text":"legacy codex answer"}]}"#, "\n",
        ),
    )
    .expect("legacy");
    std::fs::write(
        dir.join("sessions/live-legacy.jsonl"),
        concat!(
            r#"{"record_type":"state","status":"running"}"#,
            "\n",
            r#"{"role":"user","content":"legacy live question"}"#,
            "\n",
        ),
    )
    .expect("live legacy");
    std::fs::write(
        dir.join("sessions/live-meta.jsonl"),
        concat!(
            r#"{"type":"session_meta","payload":{"id":"m","status":"running"}}"#, "\n",
            r#"{"type":"response_item","payload":{"type":"message","role":"user","content":"meta live question"}}"#, "\n",
        ),
    )
    .expect("live meta");
    std::fs::write(
        dir.join("sessions/partial.jsonl"),
        r#"{"type":"response_item","payload":{"type":"message","role":"assistant","status":"in_progress","content":[{"type":"output_text","text":"partial codex"}]}}"#,
    )
    .expect("partial");
    std::fs::write(
        dir.join("sessions/fn-live.jsonl"),
        concat!(
            r#"{"type":"response_item","payload":{"type":"message","role":"user","content":"tool live question"}}"#, "\n",
            r#"{"type":"response_item","payload":{"type":"function_call","name":"shell","status":"in_progress"}}"#, "\n",
        ),
    )
    .expect("fn live");
    std::fs::write(
        dir.join("sessions/legacy-live-msg.jsonl"),
        concat!(
            r#"{"role":"user","content":"legacy message question"}"#, "\n",
            r#"{"type":"message","role":"assistant","status":"in_progress","content":"legacy streaming answer"}"#, "\n",
        ),
    )
    .expect("legacy live message");
    std::fs::write(
        dir.join("config.toml"),
        concat!(
            "model = \"o3\"\n",
            "[mcp_servers.docs]\n",
            "command = \"docs-mcp\"\n",
            "args = [\"--stdio\", \"--password\", \"tomlpassleak555\"]\n",
            "env = { DOCS_TOKEN = \"ghp_tomlenvleak1234567\" }\n",
            "bearer_token = \"tomlbearerleak4444\"\n",
            "\n",
            "[mcp_servers.\"remote.api\"]\n",
            "url = 'https://remote.example/mcp'\n",
            "[mcp_servers.\"remote.api\".http_headers]\n",
            "Authorization = \"Bearer tomlheaderleak3333\"\n",
            "[profiles.x]\n",
            "command = \"not-an-mcp\"\n",
        ),
    )
    .expect("config");
    canonical(dir)
}

#[tokio::test]
async fn codex_snapshot_dir_and_single_rollout_import_every_format_and_skip_executing_work() {
    let (_dir, daemon) = seeded("import-codex");
    let source = TestDir::new("import-codex-src");
    let root = codex_snapshot(source.path());
    let before = tree_state(source.path());
    let day = under(&root, "sessions/2026/12/01");
    let id = import_id(&preview_as(&daemon, &owner(), "codex", &root).await);
    use v1::ImportItemDisposition::New;
    let disps = dispositions(&daemon, &id);
    assert!(
        disps.keys().any(|k| k.starts_with("project:work-")),
        "cwd /work yields a project item: {disps:?}"
    );
    for expected_key in [
        "thread:sessions/2026/12/01/rollout-a.jsonl",
        "thread:sessions/2026/12/01/rollout-b.jsonl",
        "thread:sessions/2026/12/01/rollout-c.jsonl",
        "thread:sessions/legacy.jsonl",
        "thread:sessions/live-legacy.jsonl",
        "thread:sessions/live-meta.jsonl",
        "thread:sessions/partial.jsonl",
        "thread:sessions/fn-live.jsonl",
        "thread:sessions/legacy-live-msg.jsonl",
        "mcp:docs",
        "mcp:remote.api",
        "preferences:default",
    ] {
        assert_eq!(
            disps.get(expected_key),
            Some(&New),
            "{expected_key}: {disps:?}"
        );
    }
    assert!(
        !disps.contains_key("thread:sessions/2026/12/01/rollout-d.jsonl"),
        "turn_context-only rollout has zero messages and is omitted"
    );

    assert_accepted(&stage(&daemon, &id).await);
    let committed = commit(&daemon, &id).await;
    assert_accepted(&committed);
    assert_eq!(committed.result.clone().expect("mission").kind, "missions");

    let joined = all_import_mission_texts(&daemon, &id).join("\n");
    for kept in [
        "codex question",
        "codex answer",
        "event only question",
        "event only answer",
        "legacy codex question",
        "legacy codex answer",
        "executing question",
    ] {
        assert!(joined.contains(kept), "{kept} missing: {joined}");
    }
    for leaked in [
        "duplicate event",
        "sk-codexleak1234567890",
        "tomlpassleak555",
        "ghp_tomlenvleak1234567",
        "tomlbearerleak4444",
        "tomlheaderleak3333",
        "not-an-mcp",
    ] {
        assert!(!joined.contains(leaked), "{leaked} leaked: {joined}");
    }

    let remote = daemon.read(|s| {
        s.get::<v1::McpServer>("remote.api")
            .cloned()
            .expect("remote.api")
    });
    assert_eq!(remote.state, Some(v1::McpServerState::Disabled as i32));
    assert_eq!(remote.transport_key, "streamable_http");
    let remote_cfg = meta_value(&daemon, "mcp_server_config:remote.api").expect("remote.api cfg");
    assert!(remote_cfg.contains("https://remote.example/mcp"));
    assert!(!remote_cfg.contains("tomlheaderleak3333"));
    assert!(daemon.read(|s| s.get::<v1::McpServer>("docs").is_none()));

    let prefs = meta_value(&daemon, "import.preferences").expect("preferences meta");
    assert!(prefs.contains("\"default_model\":\"o3\""), "{prefs}");
    assert_eq!(tree_state(source.path()), before);

    // A turn_context-only rollout with zero messages is refused, and so is a kind alias.
    let empty_single = under(&day, "rollout-d.jsonl");
    assert_rejected(
        &preview_as(&daemon, &owner(), "codex", &empty_single).await,
        IssueCode::InvalidArgument,
    );
    let valid_single = under(&day, "rollout-b.jsonl");
    assert_rejected(
        &preview_as(&daemon, &owner(), "codex_cli", &valid_single).await,
        IssueCode::InvalidArgument,
    );
    let single_id = import_id(&preview_as(&daemon, &owner(), "codex", &valid_single).await);
    let manifest = manifest_of(&daemon, &single_id).await;
    assert_eq!(manifest.source_ref.expect("source").kind, "codex");
    assert!(dispositions(&daemon, &single_id).contains_key("thread:rollout-b.jsonl"));
    shutdown(daemon);
}

#[cfg(unix)]
#[tokio::test]
async fn credential_files_and_secrets_dirs_are_never_opened_or_imported() {
    use std::os::unix::fs::PermissionsExt;
    let (_dir, daemon) = seeded("import-deny");
    let source = TestDir::new("import-deny-src");
    let root = claude_snapshot(source.path());
    let p1 = source.path().join("projects/-work-app");
    let leak = "denylistleak-0451";
    let line = format!("{}\n", claude_line("user", &format!("credential {leak}")));
    let secrets = source.path().join("projects/secrets");
    std::fs::create_dir_all(&secrets).expect("secrets dir");
    std::fs::write(secrets.join("s.jsonl"), &line).expect("secret session");
    let mut planted = Vec::new();
    for name in [
        ".credentials.json",
        "auth.json",
        "private.key",
        "cert.pem",
        ".env",
        ".env.local",
        ".env.local.jsonl",
        "Cert.PEM.jsonl.key",
    ] {
        for dir in [source.path(), p1.as_path()] {
            let path = dir.join(name);
            std::fs::write(&path, &line).expect("planted");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).expect("chmod");
            planted.push(path);
        }
    }
    std::fs::set_permissions(&secrets, std::fs::Permissions::from_mode(0o000)).expect("chmod dir");

    let previewed = preview_as(&daemon, &owner(), "claude_code", &root).await;
    let id = import_id(&previewed);
    let items = dispositions(&daemon, &id);
    assert!(
        items.keys().all(|path| !path.contains("secrets")
            && !path.contains(".env")
            && !path.contains("Cert")),
        "denylisted entries are invisible: {items:?}"
    );
    assert_accepted(&stage(&daemon, &id).await);
    let committed = commit(&daemon, &id).await;
    assert_accepted(&committed);
    let texts = all_import_mission_texts(&daemon, &id);
    assert!(
        !texts.is_empty(),
        "real migrated transcript items must be inspected"
    );
    let joined = texts.join("\n");
    assert!(joined.contains("claude answer"), "{joined}");
    assert!(!joined.contains(leak), "{joined}");

    std::fs::set_permissions(&secrets, std::fs::Permissions::from_mode(0o700)).expect("chmod dir");
    for path in &planted {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).expect("chmod");
    }
    let readable = source.path().join("projects/secrets/s.jsonl");
    for (kind, path) in [
        ("claude_code", readable.clone()),
        ("codex", readable),
        ("codex", p1.join(".env.local.jsonl")),
        ("claude_code", source.path().join("auth.json")),
        ("t3_code", source.path().join(".credentials.json")),
        ("codex", source.path().join("private.key")),
        ("claude_code", source.path().join("cert.pem")),
        ("t3_code", source.path().join(".env")),
    ] {
        assert_rejected(
            &preview_as(&daemon, &owner(), kind, &canonical(&path)).await,
            IssueCode::InvalidArgument,
        );
    }
    shutdown(daemon);
}

#[tokio::test]
async fn snapshot_fingerprints_follow_content_not_mtime() {
    let (_dir, daemon) = seeded("import-fingerprint");
    let parent = TestDir::new("import-fingerprint-src");
    let codex_dir = parent.path().join("codex");
    std::fs::create_dir_all(&codex_dir).expect("codex dir");
    let root = codex_snapshot(&codex_dir);
    let rollout = codex_dir.join("sessions/2026/12/01/rollout-a.jsonl");

    // Live-safe snapshots tolerate mtime bumps and in-place file edits while root identity holds.
    let id = import_id(&preview_as(&daemon, &owner(), "codex", &root).await);
    bump_mtime(&rollout);
    bump_mtime(&codex_dir);
    assert_accepted(&stage(&daemon, &id).await);
    bump_mtime(&rollout);
    assert_accepted(&commit(&daemon, &id).await);

    let original = std::fs::read_to_string(&rollout).expect("rollout");
    let live_edit = import_id(&preview_as(&daemon, &owner(), "codex", &root).await);
    std::fs::write(
        &rollout,
        original.replace("codex answer", "codex answer v2"),
    )
    .expect("live edit");
    assert_accepted(
        &stage_as(
            &daemon,
            &owner(),
            &live_edit,
            1,
            Some(v1::DuplicatePolicy::KeepBoth),
        )
        .await,
    );
    assert_accepted(&commit(&daemon, &live_edit).await);

    // Replacing the snapshot root directory changes its (dev, ino) and fails the stage/commit fence.
    let replaced_stage = import_id(&preview_as(&daemon, &owner(), "codex", &root).await);
    std::fs::rename(&codex_dir, parent.path().join("codex-moved")).expect("move root");
    std::fs::create_dir_all(&codex_dir).expect("recreate root");
    codex_snapshot(&codex_dir);
    assert_rejected(
        &stage(&daemon, &replaced_stage).await,
        IssueCode::RevisionConflict,
    );

    let missions_before = daemon.read(|s| s.rows::<v1::Mission>().len());
    let replaced_commit = import_id(&preview_as(&daemon, &owner(), "codex", &root).await);
    assert_accepted(
        &stage_as(
            &daemon,
            &owner(),
            &replaced_commit,
            1,
            Some(v1::DuplicatePolicy::KeepBoth),
        )
        .await,
    );
    std::fs::remove_dir_all(&codex_dir).expect("remove root");
    assert_rejected(
        &commit(&daemon, &replaced_commit).await,
        IssueCode::RevisionConflict,
    );
    assert_eq!(
        daemon.read(|s| s.rows::<v1::Mission>().len()),
        missions_before
    );

    // Live SQLite edits inside the same T3 root stay live-safe; deleting statev2.sqlite fails the fence.
    let t3 = TestDir::new("import-fingerprint-t3");
    let t3_root = t3_snapshot(t3.path(), false);
    let db = t3.path().join("statev2.sqlite");
    let t3_id = import_id(&preview_as(&daemon, &owner(), "t3_code", &t3_root).await);
    bump_mtime(&db);
    assert_accepted(&stage(&daemon, &t3_id).await);
    let conn = rusqlite::Connection::open(&db).expect("mutate db");
    conn.execute(
        "UPDATE projection_thread_messages SET text = 'v1 answer edited' WHERE message_id = 'm2'",
        [],
    )
    .expect("edit row");
    drop(conn);
    assert_accepted(&commit(&daemon, &t3_id).await);

    let t3_removed = import_id(&preview_as(&daemon, &owner(), "t3_code", &t3_root).await);
    assert_accepted(
        &stage_as(
            &daemon,
            &owner(),
            &t3_removed,
            1,
            Some(v1::DuplicatePolicy::KeepBoth),
        )
        .await,
    );
    std::fs::remove_file(&db).expect("remove db");
    assert_rejected(
        &commit(&daemon, &t3_removed).await,
        IssueCode::RevisionConflict,
    );
    shutdown(daemon);
}

#[tokio::test]
async fn snapshot_caps_keep_500_items_skip_oversized_records_and_bound_preview_bytes() {
    let (_dir, daemon) = seeded("import-caps");
    let source = TestDir::new("import-caps-src");
    let project = source.path().join("projects/-many");
    std::fs::create_dir_all(&project).expect("project");
    for n in 0..505 {
        std::fs::write(
            project.join(format!("s{n:04}.jsonl")),
            format!("{}\n", claude_line("user", &format!("question {n}"))),
        )
        .expect("session");
    }
    // Add 400 MCP server entries alongside the 150 capped sessions -> 550 total items, capped at 500 + 1 summary.
    let mut mcp_servers = serde_json::Map::new();
    for n in 0..400 {
        mcp_servers.insert(
            format!("srv-{n:03}"),
            serde_json::json!({"command": "echo", "args": [format!("{n}")]}),
        );
    }
    std::fs::write(
        source.path().join(".claude.json"),
        serde_json::json!({"mcpServers": mcp_servers}).to_string(),
    )
    .expect("claude json");
    let root = canonical(source.path());
    let id = import_id(&preview_as(&daemon, &owner(), "claude_code", &root).await);
    let service = AkortService::new(daemon.clone());
    let mut listed = Vec::new();
    let mut token = String::new();
    loop {
        let page = service
            .list_import_items(owner_request(
                &daemon,
                v1::ListImportItemsRequest {
                    manifest_ref: manifest(&id),
                    window: Some(v1::Window {
                        target: Some(local()),
                        page: Some(v1::PageRequest {
                            page_size: 200,
                            page_token: token.clone(),
                        }),
                        ..Default::default()
                    }),
                },
            ))
            .await
            .expect("list items")
            .into_inner();
        listed.extend(page.rows);
        let info = page.page.expect("page info");
        if !info.has_more {
            break;
        }
        token = info.next_page_token;
    }
    assert_eq!(listed.len(), 501);
    let summary = listed.last().expect("summary");
    assert_eq!(summary.source_path, format!("{root}#skipped:over_limit:50"));
    assert_eq!(disposition_of(summary), v1::ImportItemDisposition::Skipped);
    let thread_items = listed
        .iter()
        .filter(|i| i.item_kind.as_deref() == Some("thread"))
        .count();
    assert_eq!(thread_items, 150, "Claude preview caps sessions at 150");
    assert_eq!(
        listed
            .iter()
            .filter(|i| disposition_of(i) == v1::ImportItemDisposition::New)
            .count(),
        500
    );
    assert_eq!(manifest_of(&daemon, &id).await.item_count, 501);
    assert_accepted(&stage(&daemon, &id).await);
    let committed = commit(&daemon, &id).await;
    assert_accepted(&committed);
    assert_eq!(
        import_items(&daemon, &id)
            .iter()
            .filter(|i| i.copy_ref.as_ref().is_some_and(|c| c.kind == "missions"))
            .count(),
        150
    );

    // Oversized >512 KiB JSONL lines are bounded and safely skipped while valid lines survive.
    let big = TestDir::new("import-caps-big");
    let huge = format!(
        "{}\n{}\n",
        claude_line("user", "small question"),
        claude_line("assistant", &"x".repeat(4 * 1024 * 1024 + 16))
    );
    std::fs::write(big.path().join("huge.jsonl"), huge).expect("huge");
    let huge_path = under(&canonical(big.path()), "huge.jsonl");
    let (big_id, big_committed) = import_snapshot(&daemon, "claude_code", &huge_path, None).await;
    assert_accepted(&big_committed);
    assert_eq!(
        all_import_mission_texts(&daemon, &big_id),
        vec!["small question"],
        "oversized 4 MiB line is skipped without aborting valid lines"
    );

    // Multi-turn files larger than the 64 KiB header window stay bounded during header-only preview.
    let wide = TestDir::new("import-caps-wide");
    let chunk = "lorem ipsum ".repeat(400);
    for n in 0..3 {
        let lines: String = (0..20)
            .map(|_| claude_line("user", &chunk) + "\n")
            .collect();
        std::fs::write(wide.path().join(format!("w{n}.jsonl")), lines).expect("wide");
    }
    let wide_root = canonical(wide.path());
    let wide_id = import_id(&preview_as(&daemon, &owner(), "claude_code", &wide_root).await);
    use v1::ImportItemDisposition::New;
    assert_eq!(
        dispositions(&daemon, &wide_id),
        [
            ("thread:w0.jsonl".into(), New),
            ("thread:w1.jsonl".into(), New),
            ("thread:w2.jsonl".into(), New),
        ]
        .into_iter()
        .collect()
    );
    shutdown(daemon);
}

#[tokio::test]
async fn snapshot_duplicate_policies_and_flavors_never_collide() {
    let (_dir, daemon) = seeded("import-dup");
    let source = TestDir::new("import-dup-src");
    let root = codex_snapshot(source.path());
    let missions_before = daemon.read(|s| s.rows::<v1::Mission>().len());
    let (first, committed) = import_snapshot(&daemon, "codex", &root, None).await;
    assert_accepted(&committed);
    let first_missions = import_items(&daemon, &first)
        .iter()
        .filter(|i| i.copy_ref.as_ref().is_some_and(|c| c.kind == "missions"))
        .count();
    assert_eq!(first_missions, 9);
    assert_eq!(
        daemon.read(|s| s.rows::<v1::Mission>().len()),
        missions_before + first_missions
    );

    let skip = import_id(&preview_as(&daemon, &owner(), "codex", &root).await);
    let manifest = manifest_of(&daemon, &skip).await;
    assert_eq!(
        manifest.duplicate_count, 12,
        "all 12 previously copied items (project + 9 threads + remote.api + preferences) are duplicates"
    );
    assert_accepted(&stage_as(&daemon, &owner(), &skip, 1, Some(v1::DuplicatePolicy::Skip)).await);
    let skipped = commit(&daemon, &skip).await;
    assert_accepted(&skipped);
    assert_eq!(skipped.result.expect("manifest").kind, "imports");
    assert_eq!(
        daemon.read(|s| s.rows::<v1::Mission>().len()),
        missions_before + first_missions
    );
    assert!(
        dispositions(&daemon, &skip)
            .values()
            .all(|d| *d == v1::ImportItemDisposition::Skipped)
    );

    let (both, kept) =
        import_snapshot(&daemon, "codex", &root, Some(v1::DuplicatePolicy::KeepBoth)).await;
    assert_accepted(&kept);
    let both_missions = import_items(&daemon, &both)
        .iter()
        .filter(|i| i.copy_ref.as_ref().is_some_and(|c| c.kind == "missions"))
        .count();
    assert_eq!(both_missions, first_missions, "keep-both copies again");
    assert!(
        daemon.read(|s| s.get::<v1::McpServer>("remote.api-2").is_some()),
        "keep-both disambiguates duplicate MCP server keys"
    );

    let replace = import_id(&preview_as(&daemon, &owner(), "codex", &root).await);
    assert_rejected(
        &stage_as(
            &daemon,
            &owner(),
            &replace,
            1,
            Some(v1::DuplicatePolicy::Replace),
        )
        .await,
        IssueCode::Unsupported,
    );

    let shared_dir = TestDir::new("import-dup-shared");
    let shared = shared_dir.path().join("shared.jsonl");
    std::fs::write(
        &shared,
        "{\"role\":\"user\",\"content\":\"shared question\"}\n",
    )
    .expect("shared");
    let file = canonical(&shared);
    let (_, session) = import_snapshot(&daemon, "session", &file, None).await;
    assert_accepted(&session);
    for flavor in ["codex", "claude_code"] {
        let other = import_id(&preview_as(&daemon, &owner(), flavor, &file).await);
        assert_eq!(
            dispositions(&daemon, &other),
            [("thread:shared.jsonl".into(), v1::ImportItemDisposition::New)]
                .into_iter()
                .collect(),
            "a session copy of the same file is not a {flavor} duplicate"
        );
        assert_eq!(manifest_of(&daemon, &other).await.duplicate_count, 0);
    }
    let (_, claude) = import_snapshot(&daemon, "claude_code", &file, None).await;
    assert_accepted(&claude);
    let again = import_id(&preview_as(&daemon, &owner(), "session", &file).await);
    assert_eq!(
        manifest_of(&daemon, &again).await.duplicate_count,
        1,
        "the session flavor still sees only its own copy"
    );
    let codex = import_id(&preview_as(&daemon, &owner(), "codex", &file).await);
    assert_eq!(manifest_of(&daemon, &codex).await.duplicate_count, 0);
    let claude_again = import_id(&preview_as(&daemon, &owner(), "claude_code", &file).await);
    assert_eq!(manifest_of(&daemon, &claude_again).await.duplicate_count, 1);
    shutdown(daemon);
}

#[tokio::test]
async fn snapshot_cancel_remove_and_visibility_stay_scoped() {
    let (_dir, daemon) = seeded("import-snap-lifecycle");
    let source = TestDir::new("import-snap-lifecycle-src");
    let root = t3_snapshot(source.path(), false);
    let phone = Actor::owner_with("principal-owner", ids::DEVICE_PHONE);
    let projects_before = project_count(&daemon);
    let missions_before = daemon.read(|s| s.rows::<v1::Mission>().len());

    let previewed = import_id(&preview_as(&daemon, &owner(), "t3_code", &root).await);
    assert_accepted(&cancel_as(&daemon, &owner(), &previewed, 1).await);
    let staged = import_id(&preview_as(&daemon, &owner(), "t3_code", &root).await);
    assert_accepted(&stage(&daemon, &staged).await);
    assert_accepted(&cancel_as(&daemon, &owner(), &staged, 2).await);
    assert_eq!(state(&daemon, &staged), "cancelled");
    assert_eq!(project_count(&daemon), projects_before);
    assert_eq!(
        daemon.read(|s| s.rows::<v1::Mission>().len()),
        missions_before
    );

    let (id, committed) = import_snapshot(&daemon, "t3_code", &root, None).await;
    assert_accepted(&committed);
    let mission_ref = committed.result.expect("mission ref");
    assert_eq!(mission_ref.kind, "missions");
    assert_rejected(
        &remove_as(&daemon, &phone, Some(mission_ref.clone()), 3).await,
        IssueCode::NotFound,
    );

    let root_id = mission_root_id(&daemon, &mission_ref.id);
    let root_thread_id = format!("thread-{root_id}");
    let service = AkortService::new(daemon.clone());
    let owner_rows = service
        .list_transcript(owner_request(
            &daemon,
            v1::ListTranscriptRequest {
                window: transcript_window(Some(&root_thread_id)),
                ..Default::default()
            },
        ))
        .await
        .expect("owner transcript")
        .into_inner()
        .rows;
    assert!(!owner_rows.is_empty());

    // Local work appended to a migrated mission's root thread blocks RemoveImport with GateBlocked.
    let (tid_for_local, extra) = (root_thread_id.clone(), format!("{root_thread_id}-local"));
    daemon
        .host(move |tx| {
            tx.put(v1::TranscriptItem {
                r#ref: Some(v1::Ref {
                    kind: "transcript".into(),
                    id: extra,
                    revision: 1,
                    ..Default::default()
                }),
                thread_id: tid_for_local,
                ordinal: 99,
                ..Default::default()
            });
            Ok(())
        })
        .await
        .expect("host")
        .expect("newer local work");
    assert_rejected(&remove(&daemon, &mission_ref).await, IssueCode::GateBlocked);
    assert_eq!(state(&daemon, &id), "committed");

    // Clean RemoveImport undoes every entity created by a KeepBoth snapshot without touching source files.
    let before_second_missions = daemon.read(|s| s.rows::<v1::Mission>().len());
    let before_second_projects = project_count(&daemon);
    let (id2, committed2) = import_snapshot(
        &daemon,
        "t3_code",
        &root,
        Some(v1::DuplicatePolicy::KeepBoth),
    )
    .await;
    assert_accepted(&committed2);
    let mission_ref2 = committed2.result.expect("second mission ref");
    let root_id2 = mission_root_id(&daemon, &mission_ref2.id);
    assert!(
        meta_value(&daemon, &format!("migrated_thread:{root_id2}")).is_some(),
        "migrated thread meta recorded before removal"
    );
    assert!(daemon.read(|s| s.get::<v1::McpServer>("t3-stdio-2").is_some()));

    assert_accepted(&remove(&daemon, &mission_ref2).await);
    assert_eq!(state(&daemon, &id2), "removed");
    assert_eq!(
        daemon.read(|s| s.rows::<v1::Mission>().len()),
        before_second_missions
    );
    assert_eq!(project_count(&daemon), before_second_projects);
    assert!(daemon.read(|s| s.get::<v1::Agent>(&root_id2).is_none()));
    assert!(thread_texts(&daemon, &format!("thread-{root_id2}")).is_empty());
    assert!(meta_value(&daemon, &format!("migrated_thread:{root_id2}")).is_none());
    assert!(daemon.read(|s| s.get::<v1::McpServer>("t3-stdio-2").is_none()));
    assert!(meta_value(&daemon, "mcp_server_config:t3-stdio-2").is_none());
    assert!(source.path().join("statev2.sqlite").is_file());
    shutdown(daemon);
}

#[tokio::test]
async fn t3_code_live_wal_migration_nests_subagents_and_imports_nested_https_mcp() {
    let (_dir, daemon) = seeded("import-t3-live-wal");
    let source = TestDir::new("import-t3-live-wal-src");
    let git_dir = TestDir::new("import-t3-proj-git");
    let plain_dir = TestDir::new("import-t3-proj-dir");
    let git_path = repo(&git_dir);
    let plain_path = canonical(plain_dir.path());

    let db_path = source.path().join("statev2.sqlite");
    let writer = rusqlite::Connection::open(&db_path).expect("open wal writer");
    writer
        .execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA wal_autocheckpoint = 0;
             CREATE TABLE projection_projects (
               project_id TEXT PRIMARY KEY,
               title TEXT,
               workspace_root TEXT,
               default_model_selection_json TEXT,
               deleted_at TEXT
             );
             CREATE TABLE orchestration_v2_projection_threads (
               thread_id TEXT PRIMARY KEY,
               project_id TEXT,
               title TEXT,
               default_provider TEXT,
               active_provider_thread_id TEXT,
               created_at TEXT,
               updated_at TEXT,
               archived_at TEXT,
               deleted_at TEXT,
               payload_json TEXT
             );
             CREATE TABLE orchestration_v2_projection_provider_threads (
               provider_thread_id TEXT PRIMARY KEY,
               driver TEXT,
               provider_instance_id TEXT,
               provider TEXT,
               payload_json TEXT
             );
             CREATE TABLE orchestration_v2_projection_messages (
               message_id TEXT PRIMARY KEY,
               thread_id TEXT NOT NULL,
               role TEXT NOT NULL,
               streaming INTEGER NOT NULL,
               created_at TEXT NOT NULL,
               payload_json TEXT NOT NULL
             );
             CREATE INDEX orchestration_v2_projection_messages_thread_created_idx
               ON orchestration_v2_projection_messages(thread_id, created_at, message_id);",
        )
        .expect("schema");
    // The real table and its indexes, so this fixture cannot drift from Umcode.
    let subagents = include_str!("../../../import/src/import/test_support/umcode_main.sql")
        .split_inclusive(';')
        .filter(|sql| {
            sql.contains("ON orchestration_v2_projection_subagents")
                || sql.contains("CREATE TABLE orchestration_v2_projection_subagents")
        });
    writer
        .execute_batch(&subagents.collect::<String>())
        .expect("subagents schema");
    writer
        .execute(
            "INSERT INTO projection_projects VALUES (?1, ?2, ?3, ?4, NULL)",
            rusqlite::params![
                "proj-git",
                "Git App",
                &git_path,
                r#"{"provider":"claude","model":"claude-sonnet-4-5"}"#,
            ],
        )
        .expect("proj-git");
    writer
        .execute(
            "INSERT INTO projection_projects VALUES (?1, ?2, ?3, NULL, NULL)",
            rusqlite::params!["proj-dir", "Notes Workspace", &plain_path],
        )
        .expect("proj-dir");
    writer
        .execute_batch(
            r#"
INSERT INTO orchestration_v2_projection_provider_threads VALUES
  ('pt-main-1', 'claude', 'claude-inst', 'anthropic', '{"nativeThreadRef":{"nativeId":"native-sess-42"},"model":"claude-sonnet-4-5"}');
INSERT INTO orchestration_v2_projection_threads VALUES
  ('t-main-1', 'proj-git', 'Ship migration', 'claude', 'pt-main-1', '2026-03-01T10:00:00Z', '2026-03-01T10:05:00Z', NULL, NULL, '{}'),
  ('t-main-2', 'proj-dir', 'Organize docs', 'codex', NULL, '2026-03-01T09:00:00Z', '2026-03-01T09:05:00Z', NULL, NULL, '{}'),
  ('t-unselected', 'proj-dir', 'Skip this thread', 'codex', NULL, '2026-03-01T08:00:00Z', '2026-03-01T08:05:00Z', NULL, NULL, '{}'),
  ('t-sub-lineage', 'proj-git', 'Subagent via lineage', 'claude', NULL, '2026-03-01T10:01:00Z', '2026-03-01T10:02:00Z', NULL, NULL, '{"lineage":{"parentThreadId":"t-main-1"}}'),
  ('t-sub-table', 'proj-git', 'Subagent via table', 'claude', NULL, '2026-03-01T10:01:30Z', '2026-03-01T10:02:30Z', NULL, NULL, '{}'),
  ('t-sub-settled', 'proj-git', 'Settled subagent', 'claude', NULL, '2026-03-01T10:01:45Z', '2026-03-01T10:02:45Z', NULL, NULL, '{"lineage":{"parentThreadId":"t-main-1"}}');
INSERT INTO orchestration_v2_projection_subagents
  (subagent_id, thread_id, parent_node_id, provider, child_thread_id, origin, status, started_at, updated_at, payload_json) VALUES
  ('sub-1', 't-main-1', 'n', 'claude', 't-sub-lineage', 'app', 'running', '1', '1', '{}'),
  ('sub-2', 't-main-1', 'n', 'claude', 't-sub-table', 'app', 'waiting', '2', '2', '{}'),
  ('sub-3', 't-main-1', 'n', 'claude', 't-sub-settled', 'app', 'completed', '3', '3', '{}');
INSERT INTO orchestration_v2_projection_messages VALUES
  ('msg-1', 't-main-1', 'user', 0, '2026-03-01T10:00:01Z', '{"text":"Migrate with token sk-ant-api03-livewalsecret987654"}'),
  ('msg-2', 't-main-1', 'assistant', 0, '2026-03-01T10:00:02Z', '{"text":"Migration plan ready."}'),
  ('msg-3', 't-main-1', 'user', 0, '2026-03-01T10:00:03Z', '{"text":"{\"password\": \"unterminated-wal-secret"}'),
  ('msg-4', 't-main-2', 'user', 0, '2026-03-01T09:00:01Z', '{"text":"Summarize project notes"}'),
  ('msg-5', 't-main-2', 'assistant', 0, '2026-03-01T09:00:02Z', '{"text":"Notes summary complete."}'),
  ('msg-6', 't-unselected', 'user', 0, '2026-03-01T08:00:01Z', '{"text":"Should stay unselected"}'),
  ('msg-7', 't-sub-lineage', 'user', 0, '2026-03-01T10:01:01Z', '{"text":"Hidden lineage subagent work"}'),
  ('msg-8', 't-sub-table', 'user', 0, '2026-03-01T10:01:31Z', '{"text":"Hidden table subagent work"}'),
  ('msg-9', 't-sub-settled', 'user', 0, '2026-03-01T10:01:46Z', '{"text":"Hidden settled subagent work"}');
"#,
        )
        .expect("rows");

    assert!(source.path().join("statev2.sqlite-wal").is_file());
    assert!(source.path().join("statev2.sqlite-shm").is_file());
    assert!(
        std::fs::metadata(source.path().join("statev2.sqlite-wal"))
            .expect("wal meta")
            .len()
            > 0,
        "active WAL must contain uncheckpointed frames"
    );

    std::fs::write(
        source.path().join("settings.json"),
        serde_json::json!({
            "mcp": {
                "servers": {
                    "nested-stdio": {
                        "transport": {
                            "type": "stdio",
                            "command": "npx",
                            "args": ["-y", "custom-stdio-mcp"],
                            "env": {
                                "NODE_ENV": "production",
                                "API_SECRET": "sk-stdio-secret-123456"
                            }
                        }
                    },
                    "nested-https": {
                        "transport": {
                            "type": "http",
                            "url": "https://mcp.custom.example/v1",
                            "headers": {
                                "Authorization": "Bearer hdr-secret-99999"
                            }
                        }
                    }
                }
            },
            "defaultModelSelection": {
                "provider": "claude",
                "model": "claude-sonnet-4-5",
                "options": { "reasoningEffort": "high" }
            }
        })
        .to_string(),
    )
    .expect("settings");

    let root = canonical(source.path());
    let before = tree_state(source.path());

    let id = import_id(&preview_as(&daemon, &owner(), "t3_code", &root).await);
    let preview_items = import_items(&daemon, &id);
    let paths: std::collections::BTreeSet<String> = preview_items
        .iter()
        .map(|i| i.source_path.clone())
        .collect();
    assert!(
        !paths.contains("thread:t-sub-lineage"),
        "lineage subagent excluded"
    );
    assert!(
        !paths.contains("thread:t-sub-table"),
        "table subagent excluded"
    );
    assert!(
        !paths.contains("thread:t-sub-settled"),
        "settled subagent excluded"
    );
    for expected in [
        "project:proj-git",
        "project:proj-dir",
        "thread:t-main-1",
        "thread:t-main-2",
        "thread:t-unselected",
        "mcp:nested-stdio",
        "mcp:nested-https",
        "preferences:default",
    ] {
        assert!(
            paths.contains(expected),
            "{expected} missing from {paths:?}"
        );
    }

    // Selective staging: omit `thread:t-unselected`.
    assert_accepted(
        &stage_selected(
            &daemon,
            &owner(),
            &id,
            1,
            None,
            vec![
                "project:proj-git".into(),
                "project:proj-dir".into(),
                "thread:t-main-1".into(),
                "thread:t-main-2".into(),
                "mcp:nested-stdio".into(),
                "mcp:nested-https".into(),
                "preferences:default".into(),
            ],
        )
        .await,
    );
    let committed = commit(&daemon, &id).await;
    assert_accepted(&committed);

    let items = import_items(&daemon, &id);
    let by_path = |path: &str| {
        items
            .iter()
            .find(|i| i.source_path == path)
            .unwrap_or_else(|| panic!("missing item {path}"))
    };

    // Git repo gets `repo_binding`; non-git existing dir gets `dir_binding`.
    let git_proj_ref = by_path("project:proj-git")
        .copy_ref
        .clone()
        .expect("git proj");
    let dir_proj_ref = by_path("project:proj-dir")
        .copy_ref
        .clone()
        .expect("dir proj");
    let git_proj = project(&daemon, &git_proj_ref.id).expect("git project");
    let dir_proj = project(&daemon, &dir_proj_ref.id).expect("dir project");
    assert_eq!(
        git_proj
            .workspace_ref
            .as_ref()
            .map(|w| (w.kind.as_str(), w.id.as_str())),
        Some(("repo_binding", git_path.as_str()))
    );
    assert_eq!(
        dir_proj
            .workspace_ref
            .as_ref()
            .map(|w| (w.kind.as_str(), w.id.as_str())),
        Some(("dir_binding", plain_path.as_str()))
    );
    assert_eq!(
        bound_root(&daemon, &git_proj_ref.id).as_deref(),
        Some(git_path.as_str())
    );
    assert_eq!(
        bound_root(&daemon, &dir_proj_ref.id).as_deref(),
        Some(plain_path.as_str())
    );

    // Selected threads become real Missions + Waiting root Agents + scrubbed TranscriptItems; unselected stays skipped.
    assert_eq!(
        disposition_of(by_path("thread:t-unselected")),
        v1::ImportItemDisposition::Skipped
    );
    assert!(by_path("thread:t-unselected").copy_ref.is_none());

    let m1_ref = by_path("thread:t-main-1").copy_ref.clone().expect("m1");
    let m1 = daemon.read(|s| s.get::<v1::Mission>(&m1_ref.id).cloned().expect("m1 row"));
    assert_eq!(m1.project_id, git_proj_ref.id);
    let m1_agent = daemon.read(|s| s.get::<v1::Agent>(&m1.root_id).cloned().expect("m1 root"));
    assert_eq!(m1_agent.state, Some(v1::AgentState::Waiting as i32));
    let m1_texts = mission_thread_texts(&daemon, &m1_ref.id);
    assert_eq!(m1_texts.len(), 4);
    assert!(m1_texts[0].contains("Migrate with token") && m1_texts[0].contains("[redacted]"));
    assert!(!m1_texts[0].contains("sk-ant-api03-livewalsecret987654"));
    assert_eq!(m1_texts[1], "Migration plan ready.");
    assert_eq!(m1_texts[2], UNSCRUBBED_PLACEHOLDER);
    assert!(m1_texts[3].starts_with("Imported from Umcode; nothing was resumed. Agents: 2."));
    let mig_meta: akort_daemon_kernel::session::MigratedThreadMeta = serde_json::from_str(
        &meta_value(&daemon, &format!("migrated_thread:{}", m1.root_id)).expect("mig meta"),
    )
    .expect("parse mig meta");
    assert_eq!(
        mig_meta.native_session_id.as_deref(),
        Some("native-sess-42")
    );
    assert_eq!(mig_meta.imported_through_ordinal, 4);

    // Its subagents are nested below the root, each with its own origin and transcript.
    let mut children: Vec<v1::Agent> = daemon.read(|s| {
        let agents = s.rows::<v1::Agent>().values();
        let nested = agents.filter(|agent| agent.parent_id.as_ref() == Some(&m1.root_id));
        nested.cloned().collect()
    });
    children.sort_by(|a, b| a.title.cmp(&b.title));
    assert_eq!(children.len(), 2);
    for (child, (title, state, source, text)) in children.iter().zip([
        (
            "Subagent via lineage · was running",
            v1::AgentState::Done,
            "t-sub-lineage",
            "Hidden lineage subagent work",
        ),
        (
            "Subagent via table · was waiting",
            v1::AgentState::Done,
            "t-sub-table",
            "Hidden table subagent work",
        ),
    ]) {
        assert_eq!(child.title, title);
        assert_eq!(child.state(), state);
        assert_eq!(child.role_key, "researcher");
        let texts = thread_texts(&daemon, &child.thread_id);
        assert_eq!((texts.len(), texts[0].as_str()), (2, text));
        let child_id = &child.r#ref.as_ref().expect("child ref").id;
        let meta = meta_value(&daemon, &format!("migrated_thread:{child_id}")).expect("child meta");
        let meta: akort_daemon_kernel::session::MigratedThreadMeta =
            serde_json::from_str(&meta).expect("parse child meta");
        assert_eq!(meta.source_thread_id, source);
        assert_eq!(meta.imported_through_ordinal, 2);
    }
    assert_eq!(m1_agent.child_count, 2);
    let counts = v1::AgentCounts {
        waiting: 1,
        done: 2,
        failed: 0,
        ..Default::default()
    };
    assert_eq!(m1.counts, Some(counts));

    let m2_ref = by_path("thread:t-main-2").copy_ref.clone().expect("m2");
    let m2 = daemon.read(|s| s.get::<v1::Mission>(&m2_ref.id).cloned().expect("m2 row"));
    assert_eq!(m2.project_id, dir_proj_ref.id);
    assert_eq!(
        mission_thread_texts(&daemon, &m2_ref.id),
        vec!["Summarize project notes", "Notes summary complete."]
    );

    let all_texts = all_import_mission_texts(&daemon, &id).join("\n");
    for excluded in [
        "Should stay unselected",
        "Hidden lineage subagent work",
        "Hidden table subagent work",
        "Hidden settled subagent work",
        "unterminated-wal-secret",
    ] {
        assert!(!all_texts.contains(excluded), "{excluded} leaked");
    }

    // Both nested stdio and https MCP servers materialized as Disabled with zero secret env/headers.
    for (key, transport) in [
        ("nested-stdio", "stdio"),
        ("nested-https", "streamable_http"),
    ] {
        let srv = daemon.read(|s| s.get::<v1::McpServer>(key).cloned().expect("mcp server"));
        assert_eq!(srv.state, Some(v1::McpServerState::Disabled as i32));
        assert_eq!(srv.transport_key, transport);
        let cfg = meta_value(&daemon, &format!("mcp_server_config:{key}")).expect("mcp cfg");
        for secret in [
            "sk-stdio-secret-123456",
            "API_SECRET",
            "hdr-secret-99999",
            "Authorization",
        ] {
            assert!(!cfg.contains(secret), "{secret} leaked into {key}: {cfg}");
        }
    }
    let stdio_cfg = meta_value(&daemon, "mcp_server_config:nested-stdio").expect("stdio cfg");
    assert!(stdio_cfg.contains("NODE_ENV") && stdio_cfg.contains("production"));
    let https_cfg = meta_value(&daemon, "mcp_server_config:nested-https").expect("https cfg");
    assert!(https_cfg.contains("https://mcp.custom.example/v1"));

    // Projects and imported items deduplicate on re-import while the unselected thread stays New.
    let re_id = import_id(&preview_as(&daemon, &owner(), "t3_code", &root).await);
    let re_disps = dispositions(&daemon, &re_id);
    assert_eq!(
        re_disps.get("project:proj-git"),
        Some(&v1::ImportItemDisposition::Duplicate)
    );
    assert_eq!(
        re_disps.get("project:proj-dir"),
        Some(&v1::ImportItemDisposition::Duplicate)
    );
    assert_eq!(
        re_disps.get("thread:t-main-1"),
        Some(&v1::ImportItemDisposition::Duplicate)
    );
    assert_eq!(
        re_disps.get("thread:t-unselected"),
        Some(&v1::ImportItemDisposition::New)
    );
    assert_eq!(
        re_disps.get("mcp:nested-stdio"),
        Some(&v1::ImportItemDisposition::Duplicate)
    );
    assert_eq!(
        re_disps.get("mcp:nested-https"),
        Some(&v1::ImportItemDisposition::Duplicate)
    );

    assert_live_wal_source_untouched(source.path(), &before);
    drop(writer);
    shutdown(daemon);
}

#[tokio::test]
async fn migrated_thread_continues_on_send_and_delivers_handoff_replay_to_harness() {
    use akort_daemon_harness::hibernation::Hibernator;
    use akort_daemon_harness::memory::FakeSampler;
    use akort_daemon_harness::runner::PoolRunner;
    use akort_daemon_harness::settle::{SettlementBridge, TurnLedger};
    use akort_daemon_kernel::session::RuntimeClass;
    use akort_providers::pool::{FakeAdapter, RuntimeAdapter, TurnObserver, TurnOutcome};
    use akort_providers::registry::RuntimeTable;

    let (dir, daemon) = seeded("import-continue");
    let proj_dir = TestDir::new("import-continue-proj");
    let proj_path = canonical(proj_dir.path());
    let source = TestDir::new("import-continue-src");

    let db_path = source.path().join("statev2.sqlite");
    let conn = rusqlite::Connection::open(&db_path).expect("create db");
    conn.execute_batch(
        "CREATE TABLE projection_projects (project_id TEXT PRIMARY KEY, title TEXT, workspace_root TEXT);
         CREATE TABLE orchestration_v2_projection_threads (
           thread_id TEXT PRIMARY KEY, project_id TEXT, title TEXT, default_provider TEXT,
           active_provider_thread_id TEXT, created_at TEXT, updated_at TEXT, payload_json TEXT
         );
         CREATE TABLE orchestration_v2_projection_provider_threads (
           provider_thread_id TEXT PRIMARY KEY, driver TEXT, provider_instance_id TEXT, provider TEXT, payload_json TEXT
         );
         CREATE TABLE orchestration_v2_projection_messages (
           message_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, role TEXT NOT NULL,
           streaming INTEGER NOT NULL, created_at TEXT NOT NULL, payload_json TEXT NOT NULL
         );
         CREATE INDEX orchestration_v2_projection_messages_thread_created_idx
           ON orchestration_v2_projection_messages(thread_id, created_at, message_id);",
    )
    .expect("schema");
    conn.execute(
        "INSERT INTO projection_projects VALUES ('p-cont', 'ContinueProj', ?1)",
        [&proj_path],
    )
    .expect("proj");
    conn.execute_batch(
        r#"
INSERT INTO orchestration_v2_projection_provider_threads VALUES
  ('pt-cont', 'claude', 'claude-local', 'anthropic', '{"nativeThreadRef":{"nativeId":"native-t3-sess-99"},"model":"claude-sonnet"}');
INSERT INTO orchestration_v2_projection_threads VALUES
  ('t-cont', 'p-cont', 'Continue feature X', 'claude', 'pt-cont', '2026-03-02T10:00:00Z', '2026-03-02T10:05:00Z', '{}');
INSERT INTO orchestration_v2_projection_messages VALUES
  ('c1', 't-cont', 'user', 0, '2026-03-02T10:00:01Z', '{"text":"Implement feature X parser"}'),
  ('c2', 't-cont', 'assistant', 0, '2026-03-02T10:00:02Z', '{"text":"Parser scaffolding added in module A."}'),
  ('c3', 't-cont', 'user', 0, '2026-03-02T10:00:03Z', '{"text":"Add error handling next"}'),
  ('c4', 't-cont', 'assistant', 0, '2026-03-02T10:00:04Z', '{"text":"Error handling implemented and tested."}');
"#,
    )
    .expect("rows");
    drop(conn);

    let route_events_before = daemon.read(|s| s.rows::<v1::RouteEvent>().len());

    let root = canonical(source.path());
    let (_, committed) = import_snapshot(&daemon, "t3_code", &root, None).await;
    assert_accepted(&committed);
    let mission_ref = committed.result.expect("mission ref");
    assert_eq!(mission_ref.kind, "missions");
    let root_id = mission_root_id(&daemon, &mission_ref.id);
    let root_thread_id = format!("thread-{root_id}");

    // Commit must not eagerly pin routes or enqueue slot reservations.
    daemon.read(|s| {
        assert!(
            s.get::<v1::Pin>(&root_id).is_none(),
            "migrated thread must not be eagerly pinned on commit"
        );
        assert_eq!(
            s.rows::<v1::RouteEvent>().len(),
            route_events_before,
            "commit must emit zero RouteEvents"
        );
    });
    let outbox_after_commit: i64 = count(
        &daemon,
        &format!("SELECT COUNT(*) FROM outbox WHERE target_id = '{root_id}'"),
    );
    assert_eq!(
        outbox_after_commit, 0,
        "commit must enqueue zero outbox rows for migrated agents"
    );

    let resolver = Arc::new(
        WorkspaceResolver::new([])
            .expect("resolver")
            .with_state_dir(dir.path()),
    );
    assert_eq!(
        daemon.read(|s| resolver.resolve_agent(s, &root_id)),
        Ok(std::path::PathBuf::from(&proj_path)),
        "non-git migrated project resolves cleanly through WorkspaceResolver"
    );

    // First follow-up SendRequest lazily pins the migrated route and enqueues OUTBOX_KIND_SEND.
    let send1 = stage_and_send_message(
        &daemon,
        &mission_ref.id,
        &root_id,
        &root_thread_id,
        "Continue with module B integration",
    )
    .await;
    assert_accepted(&send1);
    let pin = daemon
        .read(|s| s.get::<v1::Pin>(&root_id).cloned())
        .expect("migrated thread lazily pinned on first SendRequest");
    let harness_key = pin.route.as_ref().expect("route").harness_key.clone();
    let static_harness: &'static str = match harness_key.as_str() {
        "claude" => "claude",
        "codex" => "codex",
        other => panic!("unexpected seeded harness key: {other}"),
    };
    let fake = Arc::new(FakeAdapter::new(static_harness, RuntimeClass::Multiplexed));
    let registry = RuntimeTable::empty().with(fake.clone() as Arc<dyn RuntimeAdapter>);
    let hibernator = Arc::new(
        Hibernator::new(
            daemon.clone(),
            Arc::new(FakeSampler::new(10.0)),
            clock(),
            Arc::new(akort_daemon_containment::process::ProcfsHost),
        )
        .with_registry(&registry)
        .with_launch_specs(resolver),
    );
    let ledger = Arc::new(TurnLedger::new(daemon.clone()));
    let runner = PoolRunner::new(
        daemon.clone(),
        &registry,
        hibernator.clone(),
        ledger.clone(),
    );
    let texts_after_send1 = mission_thread_texts(&daemon, &mission_ref.id);
    assert_eq!(texts_after_send1.len(), 5);
    assert_eq!(texts_after_send1[4], "Continue with module B integration");
    let send_outbox: i64 = count(
        &daemon,
        &format!(
            "SELECT COUNT(*) FROM outbox WHERE kind = '{}' AND target_id = '{}'",
            akort_daemon_kernel::outbox::OUTBOX_KIND_SEND,
            root_id
        ),
    );
    assert_eq!(
        send_outbox, 1,
        "SendRequest enqueues a runnable OUTBOX_KIND_SEND"
    );

    for _ in 0..8 {
        daemon
            .drain_agent_outbox_gated(&runner, hibernator.clone())
            .await
            .expect("drain turn 1");
        if !fake.delivered_turns().is_empty() {
            break;
        }
        hibernator.join_resumes().await;
    }
    let delivered = fake.delivered_turns();
    assert_eq!(delivered.len(), 1, "first follow-up turn delivered");
    let first = &delivered[0];
    assert!(
        first
            .text
            .contains("## Message\nContinue with module B integration"),
        "turn 1 must include role instructions alongside follow-up message: {}",
        first.text
    );
    let replay = first
        .replay
        .as_ref()
        .expect("turn 1 must carry migration continuation HandoffReplay");
    assert_eq!(replay.covered_from, 1);
    assert_eq!(replay.covered_to, 4);
    let summary = replay.summary.as_deref().expect("replay summary");
    assert!(
        summary.contains("Migrated from t3_code (thread t-cont)")
            && summary.contains("native session native-t3-sess-99"),
        "unexpected migration provenance summary: {summary}"
    );
    assert_eq!(replay.messages.len(), 4);
    assert_eq!(replay.messages[0].text, "Implement feature X parser");
    assert_eq!(
        replay.messages[3].text,
        "Error handling implemented and tested."
    );

    let specs = fake.launch_specs();
    assert!(!specs.is_empty());
    assert_eq!(specs[0].1.cwd, std::path::PathBuf::from(&proj_path));

    // Settle turn 1 and send a second follow-up turn: migration replay must NOT be re-injected.
    let attempt1 = first.attempt.clone();
    SettlementBridge::new(ledger.clone())
        .on_turn_settled(&root_id, &attempt1, TurnOutcome::Completed)
        .await;
    if let Some(ticket) = ledger.ticket(&attempt1.intent_key) {
        ticket.wait().await;
    }

    let send2 = stage_and_send_message(
        &daemon,
        &mission_ref.id,
        &root_id,
        &root_thread_id,
        "Run the verification suite now",
    )
    .await;
    assert_accepted(&send2);
    for _ in 0..8 {
        daemon
            .drain_agent_outbox_gated(&runner, hibernator.clone())
            .await
            .expect("drain turn 2");
        if fake.delivered_turns().len() >= 2 {
            break;
        }
        hibernator.join_resumes().await;
    }
    let delivered = fake.delivered_turns();
    assert_eq!(delivered.len(), 2, "second follow-up turn delivered");
    let second = &delivered[1];
    assert_eq!(second.text, "Run the verification suite now");
    assert_eq!(
        second.replay, None,
        "second follow-up turn must NOT re-inject migration continuation replay"
    );
    shutdown(daemon);
}

#[ignore = "reads live ~/.t3/userdata read-only"]
#[tokio::test]
async fn real_t3_userdata_readonly_e2e_migration_and_continuation() {
    use akort_daemon_kernel::session::{SessionKey, SessionLaunch};
    use akort_daemon_mission::harness::session_store;
    use akort_daemon_runtime::bound;
    use akort_providers::pool::TurnAttempt;

    let home = std::env::var_os("HOME").expect("HOME set");
    let userdata = std::path::PathBuf::from(home).join(".t3/userdata");
    assert!(
        userdata.join("statev2.sqlite").is_file(),
        "expected live ~/.t3/userdata/statev2.sqlite"
    );
    let source_root = canonical(&userdata);

    let list_names = |dir: &Path| -> std::collections::BTreeSet<String> {
        std::fs::read_dir(dir)
            .expect("read userdata dir")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .collect()
    };
    let names_before = list_names(&userdata);

    struct IsolatedE2eDir(std::path::PathBuf);
    impl Drop for IsolatedE2eDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let state_dir = std::path::PathBuf::from("/tmp/akort-migration-e2e")
        .join(format!("run-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&state_dir).expect("create isolated state dir");
    let _guard = IsolatedE2eDir(state_dir.clone());
    let daemon = akort_daemon_runtime::daemon::AkortDaemon::open(
        akort_daemon_runtime::daemon::DaemonConfig::new(&state_dir)
            .with_environment(ids::ENV_LOCAL, ids::ENV_LOCAL)
            .with_clock(clock()),
    )
    .expect("open isolated daemon");

    let t0 = std::time::Instant::now();
    let previewed = preview_as(&daemon, &owner(), "t3_code", &source_root).await;
    let preview_ms = t0.elapsed().as_millis();
    let id = import_id(&previewed);
    let items = import_items(&daemon, &id);

    let project_items: Vec<&v1::ImportItem> = items
        .iter()
        .filter(|i| i.item_kind.as_deref() == Some("project"))
        .collect();
    let thread_items: Vec<&v1::ImportItem> = items
        .iter()
        .filter(|i| i.item_kind.as_deref() == Some("thread"))
        .collect();
    let mcp_items: Vec<&v1::ImportItem> = items
        .iter()
        .filter(|i| i.item_kind.as_deref() == Some("mcp_server"))
        .collect();

    println!(
        "[real_t3_userdata_e2e] preview_ms={preview_ms} total_items={} projects={} threads={} mcp_servers={}",
        items.len(),
        project_items.len(),
        thread_items.len(),
        mcp_items.len()
    );
    assert!(!project_items.is_empty(), "expected projects > 0");
    assert!(!thread_items.is_empty(), "expected threads > 0");
    assert!(
        thread_items.len() <= 250,
        "expected threads <= 250 (subagents excluded), got {}",
        thread_items.len()
    );
    assert!(!mcp_items.is_empty(), "expected mcp_servers >= 1");
    assert!(
        preview_ms < 15_000,
        "preview took {preview_ms}ms (limit 15000ms)"
    );

    let mut selected: Vec<String> = Vec::new();
    selected.extend(project_items.iter().take(2).map(|i| i.source_path.clone()));
    selected.extend(thread_items.iter().take(3).map(|i| i.source_path.clone()));
    selected.extend(mcp_items.iter().map(|i| i.source_path.clone()));

    assert_accepted(&stage_selected(&daemon, &owner(), &id, 1, None, selected).await);
    let t_commit = std::time::Instant::now();
    let committed = commit(&daemon, &id).await;
    let commit_ms = t_commit.elapsed().as_millis();
    assert_accepted(&committed);

    let committed_projects = daemon.read(|s| s.rows::<v1::Project>().len());
    let committed_missions: Vec<v1::Mission> =
        daemon.read(|s| s.rows::<v1::Mission>().values().cloned().collect());
    let committed_mcps = daemon.read(|s| s.rows::<v1::McpServer>().len());
    println!(
        "[real_t3_userdata_e2e] commit_ms={commit_ms} committed_projects={committed_projects} committed_missions={} committed_mcps={committed_mcps}",
        committed_missions.len()
    );
    assert!(committed_projects >= 1, "expected materialized projects");
    assert!(
        !committed_missions.is_empty(),
        "expected materialized missions"
    );
    assert!(committed_mcps >= 1, "expected materialized MCP servers");

    for m in &committed_missions {
        let mid = m.r#ref.as_ref().expect("mission ref").id.as_str();
        let root_agent = daemon.read(|s| s.get::<v1::Agent>(&m.root_id).cloned().expect("root"));
        assert_eq!(root_agent.state, Some(v1::AgentState::Waiting as i32));
        let turns = mission_thread_texts(&daemon, mid);
        assert!(
            !turns.is_empty(),
            "migrated mission {mid} must have scrubbed transcript items"
        );
    }

    // Register a test harness/pool/model/account in the isolated daemon and continue the first mission.
    daemon
        .host(|tx| {
            tx.put(v1::Harness {
                r#ref: Some(tx.make_ref("harnesses", "claude", 1)),
                harness_key: "claude".into(),
                label: "Claude".into(),
                connection: Some(v1::HarnessConnection::Connected as i32),
                account_count: 1,
                ..Default::default()
            });
            tx.put(v1::Pool {
                r#ref: Some(tx.make_ref("pools", "e2e-pool", 1)),
                pool_key: "e2e-pool".into(),
                harness_key: "claude".into(),
                label: "E2E Pool".into(),
                account_count: 1,
            });
            tx.put(v1::Model {
                r#ref: Some(tx.make_ref("models", "claude:claude-sonnet", 1)),
                harness_key: "claude".into(),
                model_key: "claude-sonnet".into(),
                label: "Claude Sonnet".into(),
                discovered_at: Some(akort_daemon_kernel::clock::ts(tx.now)),
                ..Default::default()
            });
            tx.put(v1::Account {
                r#ref: Some(tx.make_ref("accounts", "acct-e2e", 1)),
                harness_key: "claude".into(),
                label: "E2E Account".into(),
                status: Some(v1::AccountLifecycleStatus::AccountStatusActive as i32),
                health: Some(v1::AccountHealth::Healthy as i32),
                ..Default::default()
            });
            tx.internal().accounts.insert(
                "acct-e2e".into(),
                akort_daemon_kernel::state::AccountMeta {
                    pool_key: "e2e-pool".into(),
                    ..Default::default()
                },
            );
            akort_daemon_routing::routing::accounts::register_source(
                tx,
                "claude",
                "acct-e2e",
                "E2E Account",
                0,
                akort_daemon_routing::routing::accounts::SourceBinding::OwnHome,
            )
            .expect("source");
            Ok(())
        })
        .await
        .expect("host")
        .expect("seed e2e harness");

    let first_mission = &committed_missions[0];
    let first_mission_id = first_mission.r#ref.as_ref().expect("ref").id.clone();
    let first_root_id = first_mission.root_id.clone();
    let first_thread_id = format!("thread-{first_root_id}");

    let send_rc = stage_and_send_message(
        &daemon,
        &first_mission_id,
        &first_root_id,
        &first_thread_id,
        "Summarize where we left off and propose the next step.",
    )
    .await;
    assert_accepted(&send_rc);

    let outbox_count = count(
        &daemon,
        &format!(
            "SELECT COUNT(*) FROM outbox WHERE kind = '{}' AND target_id = '{}'",
            akort_daemon_kernel::outbox::OUTBOX_KIND_SEND,
            first_root_id
        ),
    );
    assert_eq!(outbox_count, 1, "SendRequest enqueued OUTBOX_KIND_SEND");

    let pin = daemon
        .read(|s| s.get::<v1::Pin>(&first_root_id).cloned())
        .expect("auto-pinned on Send");
    let turn_id = daemon.read(|s| {
        s.internal
            .agents
            .get(&first_root_id)
            .expect("agent meta")
            .turn_id
            .clone()
    });
    let key = SessionKey {
        agent_id: first_root_id.clone(),
        harness_key: pin.route.as_ref().expect("route").harness_key.clone(),
        provider_key: "anthropic".into(),
        account_key: pin.account_key.clone(),
    };
    let prepared = bound::harness::write(&daemon, {
        let key = key.clone();
        let turn_id = turn_id.clone();
        move |tx| {
            session_store::create_warm(
                tx,
                &key,
                &SessionLaunch {
                    pid: None,
                    start_identity: None,
                    external_session_id: "e2e-ext-1".into(),
                    control_channel_uri: None,
                    session_bind_token: "e2e-bind-1".into(),
                    process_group_token: None,
                },
                1,
            )?;
            let attempt = TurnAttempt {
                intent_key: "e2e-send-1".into(),
                turn_id,
                turn_generation: 1,
            };
            session_store::prepare_delivery(tx, &key, &attempt)
        }
    })
    .await
    .expect("prepare_delivery");

    assert!(prepared.is_migration_continuation);
    let replay = prepared
        .replay
        .expect("expected bounded HandoffReplay on first continuation turn");
    assert!(replay.covered_to >= replay.covered_from);
    assert!(
        replay
            .summary
            .as_deref()
            .is_some_and(|s| s.contains("Migrated from t3_code")),
        "expected migration summary header"
    );
    let replay_bytes: usize = replay.summary.as_deref().map_or(0, str::len)
        + replay.messages.iter().map(|m| m.text.len()).sum::<usize>();
    println!(
        "[real_t3_userdata_e2e] replay covered={}..={} messages={} bytes={}",
        replay.covered_from,
        replay.covered_to,
        replay.messages.len(),
        replay_bytes
    );
    assert!(replay_bytes <= 8_500, "replay must stay bounded");

    let names_after = list_names(&userdata);
    let added: Vec<_> = names_after.difference(&names_before).collect();
    assert!(
        added.is_empty(),
        "test must create zero new files in ~/.t3/userdata, found: {added:?}"
    );
    shutdown(daemon);
}
