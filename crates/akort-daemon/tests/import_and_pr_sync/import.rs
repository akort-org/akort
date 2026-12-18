// SPDX-License-Identifier: AGPL-3.0-only
use std::path::Path;
use std::sync::Arc;

use akort_daemon::fixture::ids;
use akort_daemon::harness::workspace::WorkspaceResolver;
use akort_daemon::server::AkortService;
use akort_daemon::v1::IssueCode;
use akort_daemon::v1::mission_service_server::MissionService;
use akort_daemon::{Actor, AkortDaemon, v1};

use crate::common::*;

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
    std::fs::canonicalize(path)
        .expect("canonical")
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

    std::os::unix::fs::symlink(outside.path(), source.path().join("src/escape")).expect("escape");
    assert_rejected(&preview(&daemon, &path).await, invalid);
    std::fs::remove_file(source.path().join("src/escape")).expect("unlink escape");
    std::os::unix::fs::symlink(
        source.path().join("src/main.rs"),
        source.path().join("alias"),
    )
    .expect("inner symlink");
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

    let staged = import_id(&preview(&daemon, &path).await);
    assert_accepted(&stage(&daemon, &staged).await);
    std::fs::write(root.join("added.rs"), "// new").expect("tree change");
    assert_rejected(&commit(&daemon, &staged).await, IssueCode::RevisionConflict);

    let removed = import_id(&preview(&daemon, &path).await);
    assert_accepted(&stage(&daemon, &removed).await);
    std::fs::remove_dir_all(&root).expect("remove source");
    assert_rejected(
        &commit(&daemon, &removed).await,
        IssueCode::RevisionConflict,
    );
    assert_eq!(state(&daemon, &removed), "staged");
    assert!(projects_at(&daemon, &path).is_empty());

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

    let texts = daemon.read(|s| {
        let mut items: Vec<_> = s
            .rows::<v1::TranscriptItem>()
            .values()
            .filter(|item| item.thread_id == thread.id)
            .cloned()
            .collect();
        items.sort_by_key(|item| item.ordinal);
        items
            .into_iter()
            .map(|item| match item.body {
                Some(v1::transcript_item::Body::Text(text)) => (text.author_role, text.text),
                other => panic!("non-text import item {other:?}"),
            })
            .collect::<Vec<_>>()
    });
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
    let left = daemon.read(|s| {
        s.rows::<v1::TranscriptItem>()
            .values()
            .filter(|item| item.thread_id == thread.id)
            .count()
    });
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
    let phone = Actor::device("principal-owner", ids::DEVICE_PHONE);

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
    let phone = Actor::device("principal-owner", ids::DEVICE_PHONE);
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
async fn create_project_refuses_the_import_only_repo_binding_kind() {
    let (_dir, daemon) = seeded("import-forge-create");
    let forged = TestDir::new("import-forge-create-src");
    let path = repo(&forged);
    let projects = project_count(&daemon);
    let receipt = daemon
        .submit(
            &owner(),
            v1::CreateProjectRequest {
                meta: meta_as(&owner(), 0),
                workspace_ref: Some(v1::Ref {
                    kind: "repo_binding".into(),
                    id: path.clone(),
                    ..Default::default()
                }),
            },
        )
        .await
        .expect("create project transport");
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
        akort_daemon::server::DEVICE_HEADER,
        tonic::metadata::MetadataValue::from_static(ids::DEVICE_PHONE),
    );
    request.metadata_mut().insert(
        akort_daemon::server::CREDENTIAL_HEADER,
        tonic::metadata::MetadataValue::from_static(ids::DEVICE_PHONE_CREDENTIAL),
    );
    request
}

#[tokio::test]
async fn list_imports_and_items_are_scoped_to_the_creating_actor_or_the_owner() {
    let (_dir, daemon) = seeded("import-list");
    let source = TestDir::new("import-list-src");
    let path = repo(&source);
    let phone = Actor::device("principal-owner", ids::DEVICE_PHONE);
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
    let minted = akort_daemon::mcp::McpTokenAuthority::new()
        .expect("authority")
        .mint_agent_token(
            daemon,
            akort_daemon::mcp::MintTokenSpec {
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
        akort_daemon::server::CREDENTIAL_HEADER,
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

    let combined: String = daemon.read(|s| {
        let mut items: Vec<_> = s
            .rows::<v1::TranscriptItem>()
            .values()
            .filter(|item| item.thread_id == thread.id)
            .cloned()
            .collect();
        items.sort_by_key(|item| item.ordinal);
        items
            .into_iter()
            .filter_map(|item| match item.body {
                Some(v1::transcript_item::Body::Text(text)) => Some(text.text),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    });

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
    let phone = Actor::device("principal-owner", ids::DEVICE_PHONE);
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
    let theirs = import_id(&preview_as(&daemon, &phone, "repo", &path).await);
    let expected_head = daemon.head();
    let expected_env = daemon.environment_id().to_owned();
    let expected_epoch = daemon.stream_epoch().to_owned();

    // 1. Works in autocommit mode (`read_sql_authorized`).
    let (owner_rows, owner_cut) = daemon
        .read_sql_authorized(&owner(), akort_daemon::authz::ReadScope::HostAdmin, |sql| {
            akort_daemon::import::list_manifests_with_cut(sql, None)
        })
        .await
        .expect("owner list_manifests_with_cut");
    assert_eq!(owner_cut.env, expected_env);
    assert_eq!(owner_cut.epoch, expected_epoch);
    assert_eq!(owner_cut.head, expected_head);
    let owner_ids: Vec<String> = owner_rows.into_iter().map(|(id, _)| id).collect();
    let mut expected_ids = vec![mine.clone(), theirs.clone()];
    expected_ids.sort();
    assert_eq!(owner_ids, expected_ids);

    // 2. Works inside an already-open SQLite read transaction (`read_state_and_sql_authorized`).
    let mine_for_tx = mine.clone();
    let (items, item_cut) = daemon
        .read_state_and_sql_authorized(
            &owner(),
            akort_daemon::authz::ReadScope::HostAdmin,
            move |_state, sql| akort_daemon::import::list_items_with_cut(sql, &mine_for_tx, None),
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
            akort_daemon::authz::ReadScope::HostAdmin,
            move |sql| akort_daemon::import::list_manifests_with_cut(sql, Some(&phone_principal)),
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
            akort_daemon::authz::ReadScope::HostAdmin,
            move |sql| {
                akort_daemon::import::list_items_with_cut(sql, &mine_hidden, Some(&phone_principal))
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

    let combined: String = daemon.read(|s| {
        let mut items: Vec<_> = s
            .rows::<v1::TranscriptItem>()
            .values()
            .filter(|item| item.thread_id == thread.id)
            .cloned()
            .collect();
        items.sort_by_key(|item| item.ordinal);
        items
            .into_iter()
            .filter_map(|item| match item.body {
                Some(v1::transcript_item::Body::Text(text)) => Some(text.text),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    });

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
    let stored = daemon.read(|s| {
        s.rows::<v1::TranscriptItem>()
            .values()
            .find(|item| item.thread_id == trunc_thread.id)
            .cloned()
            .expect("stored truncated row")
    });
    let Some(v1::transcript_item::Body::Text(seg)) = stored.body.as_ref() else {
        panic!("expected text body");
    };
    assert!(
        !seg.text.contains(truncated_secret),
        "truncated secret must still be redacted in storage: {}",
        seg.text
    );
    let parsed_scope =
        akort_daemon::import::parse_imported_author(&seg.author_id).expect("import scope metadata");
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

    let stored = daemon.read(|s| {
        s.rows::<v1::TranscriptItem>()
            .values()
            .find(|item| item.thread_id == block_thread.id)
            .cloned()
            .expect("stored block row")
    });
    let Some(v1::transcript_item::Body::Text(seg)) = stored.body.as_ref() else {
        panic!("expected text body");
    };
    let parsed_scope =
        akort_daemon::import::parse_imported_author(&seg.author_id).expect("import scope");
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

    let q_stored = daemon.read(|s| {
        s.rows::<v1::TranscriptItem>()
            .values()
            .find(|item| item.thread_id == q_thread.id)
            .cloned()
            .expect("stored quoted block row")
    });
    let Some(v1::transcript_item::Body::Text(q_seg)) = q_stored.body.as_ref() else {
        panic!("expected text body");
    };
    assert!(
        !q_seg.text.contains("[redacted]"),
        "block scalar indicator `|` must not be replaced by `[redacted]`: {}",
        q_seg.text
    );
    let q_scope =
        akort_daemon::import::parse_imported_author(&q_seg.author_id).expect("import scope");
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
    let f_stored = daemon.read(|s| {
        s.rows::<v1::TranscriptItem>()
            .values()
            .find(|item| item.thread_id == f_thread.id)
            .cloned()
            .expect("stored fake redacted row")
    });
    let Some(v1::transcript_item::Body::Text(f_seg)) = f_stored.body.as_ref() else {
        panic!("expected text body");
    };
    let f_scope =
        akort_daemon::import::parse_imported_author(&f_seg.author_id).expect("import scope");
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
    let t_stored = daemon.read(|s| {
        s.rows::<v1::TranscriptItem>()
            .values()
            .find(|item| item.thread_id == t_thread.id)
            .cloned()
            .expect("stored trailing redacted row")
    });
    let Some(v1::transcript_item::Body::Text(t_seg)) = t_stored.body.as_ref() else {
        panic!("expected text body");
    };
    let t_scope =
        akort_daemon::import::parse_imported_author(&t_seg.author_id).expect("import scope");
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
    let cb_stored = daemon.read(|s| {
        s.rows::<v1::TranscriptItem>()
            .values()
            .find(|item| item.thread_id == cb_thread.id)
            .cloned()
            .expect("stored comment block row")
    });
    let Some(v1::transcript_item::Body::Text(cb_seg)) = cb_stored.body.as_ref() else {
        panic!("expected text body");
    };
    let cb_scope =
        akort_daemon::import::parse_imported_author(&cb_seg.author_id).expect("import scope");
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

        let stored = daemon.read(|s| {
            s.rows::<v1::TranscriptItem>()
                .values()
                .find(|item| item.thread_id == r_thread.id)
                .cloned()
                .expect("stored redacted comma row")
        });
        let Some(v1::transcript_item::Body::Text(seg)) = stored.body.as_ref() else {
            panic!("expected text body");
        };
        let scope =
            akort_daemon::import::parse_imported_author(&seg.author_id).expect("import scope");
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
    let f_stored = daemon.read(|s| {
        s.rows::<v1::TranscriptItem>()
            .values()
            .find(|item| item.thread_id == f_thread.id)
            .cloned()
            .expect("stored fake json comma row")
    });
    let Some(v1::transcript_item::Body::Text(f_seg)) = f_stored.body.as_ref() else {
        panic!("expected text body");
    };
    let f_scope =
        akort_daemon::import::parse_imported_author(&f_seg.author_id).expect("import scope");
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
    let m_stored = daemon.read(|s| {
        s.rows::<v1::TranscriptItem>()
            .values()
            .find(|item| item.thread_id == m_thread.id)
            .cloned()
            .expect("stored malformed json row")
    });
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
    let m_scope =
        akort_daemon::import::parse_imported_author(&m_seg.author_id).expect("import scope");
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
    akort_daemon::import::list_items(&conn, id, None)
        .expect("items")
        .into_iter()
        .map(|(_, item)| item)
        .collect()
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
    daemon.read(|s| {
        let mut items: Vec<_> = s
            .rows::<v1::TranscriptItem>()
            .values()
            .filter(|item| item.thread_id == thread)
            .cloned()
            .collect();
        items.sort_by_key(|item| item.ordinal);
        items
            .into_iter()
            .map(|item| match item.body {
                Some(v1::transcript_item::Body::Text(text)) => text.text,
                other => panic!("non-text import item {other:?}"),
            })
            .collect()
    })
}

fn import_thread_rows(daemon: &AkortDaemon, id: &str) -> usize {
    let thread = format!("{}{id}", akort_daemon::import::IMPORT_THREAD_PREFIX);
    daemon.read(|s| {
        s.rows::<v1::TranscriptItem>()
            .values()
            .filter(|item| item.thread_id == thread)
            .count()
    })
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
CREATE TABLE projection_turns (thread_id TEXT, turn_id TEXT, state TEXT);
CREATE TABLE orchestration_v2_projection_threads (thread_id TEXT PRIMARY KEY, project_id TEXT, title TEXT,
  default_provider TEXT, created_at TEXT, updated_at TEXT, archived_at TEXT, deleted_at TEXT, payload_json TEXT);
CREATE TABLE orchestration_v2_projection_messages (message_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, run_id TEXT,
  node_id TEXT, role TEXT NOT NULL, streaming INTEGER NOT NULL, created_at TEXT NOT NULL, updated_at TEXT NOT NULL,
  payload_json TEXT NOT NULL);
CREATE TABLE orchestration_v2_projection_runs (run_id TEXT, thread_id TEXT, status TEXT, completed_at TEXT);
CREATE TABLE orchestration_v2_projection_provider_sessions (thread_id TEXT, status TEXT);
";

const T3_SECRET: &str = "sk-ant-api03-t3snapshotsecret123456";

/// A T3/Umcode `statev2.sqlite` with v1 and v2 projections, one eligible thread per schema and every live shape.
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
INSERT INTO projection_turns VALUES ('t-ok', 'u1', 'completed'), ('t-turn', 'u3', 'pending');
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
  ('n7', 'v2-bad', 'r5', NULL, 'assistant', 0, '2026-01-01T00:00:02Z', '2026-01-01', '{{\"text\":\"bad thread answer\"}}');
INSERT INTO orchestration_v2_projection_runs VALUES ('r1', 'v2-ok', 'completed', '2026-01-01'),
  ('r2', 'v2-run', 'running', NULL);
INSERT INTO orchestration_v2_projection_provider_sessions VALUES ('v2-ok', 'stopped'), ('v2-prov', 'active');
"
    ))
    .expect("rows");
    drop(conn);
}

/// A quiesced T3 snapshot directory: `statev2.sqlite` plus MCP definitions in `settings.json` and `mcp.json`.
fn t3_snapshot(dir: &Path, wal: bool) -> String {
    write_t3_db(&dir.join("statev2.sqlite"), wal);
    std::fs::write(
        dir.join("settings.json"),
        r#"{"mcpServers":{"github":{"command":"npx","args":["-y","gh-mcp","--token","ghp_settingsleak123456789"],"env":{"GITHUB_TOKEN":"ghp_envleak1234567890"}}}}"#,
    )
    .expect("settings");
    std::fs::write(
        dir.join("mcp.json"),
        r#"{"servers":{"linear":{"url":"https://user:mcppass999@mcp.linear.app/sse","headers":{"Authorization":"Bearer headerleak123456"}}}}"#,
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
    let (_dir, daemon) = seeded("import-t3");
    let source = TestDir::new("import-t3-src");
    let root = t3_snapshot(source.path(), false);
    let db = under(&root, "statev2.sqlite");
    let before = tree_state(source.path());

    let id = import_id(&preview_as(&daemon, &owner(), "t3_code", &root).await);
    assert_eq!(
        source_kind_column(&daemon, &id),
        "session",
        "the 0012 CHECK only admits repo|session"
    );
    let manifest = manifest_of(&daemon, &id).await;
    let source_ref = manifest.source_ref.clone().expect("source ref");
    assert_eq!(
        (source_ref.kind.as_str(), source_ref.id.as_str()),
        ("t3_code", root.as_str())
    );
    use v1::ImportItemDisposition::{New, Skipped};
    let expected: std::collections::BTreeMap<String, v1::ImportItemDisposition> = [
        (format!("{db}#thread:t-ok"), New),
        (format!("{db}#thread:v2-ok"), New),
        (format!("{db}#thread:t-live"), Skipped),
        (format!("{db}#thread:t-turn"), Skipped),
        (format!("{db}#thread:t-deleted"), Skipped),
        (format!("{db}#thread:t-sys"), Skipped),
        (format!("{db}#thread:v2-run"), Skipped),
        (format!("{db}#thread:v2-stream"), Skipped),
        (format!("{db}#thread:v2-prov"), Skipped),
        (format!("{db}#thread:v2-bad"), Skipped),
        (format!("{}#mcp:github", under(&root, "settings.json")), New),
        (format!("{}#mcp:linear", under(&root, "mcp.json")), New),
    ]
    .into_iter()
    .collect();
    assert_eq!(dispositions(&daemon, &id), expected);
    assert_eq!(manifest.item_count, expected.len() as u64);
    assert_eq!(manifest.duplicate_count, 0);

    assert_accepted(&stage(&daemon, &id).await);
    let committed = commit(&daemon, &id).await;
    assert_accepted(&committed);
    let thread = committed.result.clone().expect("thread ref");
    assert_eq!(
        (thread.kind.as_str(), thread.id.as_str()),
        ("threads", format!("import-{id}").as_str())
    );
    let texts = thread_texts(&daemon, &thread.id);
    let joined = texts.join("\n");
    for kept in ["v1 question", "v1 answer", "v2 question", "v2 answer"] {
        assert!(joined.contains(kept), "{kept} missing: {joined}");
    }
    let q = texts
        .iter()
        .position(|t| t.contains("v1 question"))
        .expect("q");
    let a = texts
        .iter()
        .position(|t| t.contains("v1 answer"))
        .expect("a");
    assert!(q < a, "turns follow created_at order: {texts:?}");
    for excluded in [
        "live question",
        "pending turn question",
        "deleted question",
        "system only",
        "running question",
        "partial",
        "provider live",
        "malformed payload text",
        "bad thread answer",
    ] {
        assert!(!joined.contains(excluded), "{excluded} leaked: {joined}");
    }
    for secret in [
        T3_SECRET,
        "ghp_settingsleak123456789",
        "ghp_envleak1234567890",
        "mcppass999",
        "headerleak123456",
        "GITHUB_TOKEN",
    ] {
        assert!(!joined.contains(secret), "{secret} leaked: {joined}");
    }
    let mcp: Vec<&String> = texts
        .iter()
        .filter(|t| t.contains("gh-mcp") || t.contains("mcp.linear.app"))
        .collect();
    assert_eq!(mcp.len(), 2, "both MCP servers kept as metadata: {texts:?}");
    for def in mcp {
        let value: serde_json::Value = serde_json::from_str(def).expect("mcp json");
        assert_eq!(value["enabled"], serde_json::json!(false), "{def}");
        assert_eq!(value["disabled"], serde_json::json!(true), "{def}");
        assert_eq!(value["inert"], serde_json::json!(true), "{def}");
        assert!(
            value.get("env").is_none() && value.get("headers").is_none(),
            "{def}"
        );
    }
    let items = import_items(&daemon, &id);
    for item in &items {
        match disposition_of(item) {
            v1::ImportItemDisposition::Imported => {
                assert_eq!(item.copy_ref.as_ref(), Some(&thread))
            }
            v1::ImportItemDisposition::Skipped => assert!(item.copy_ref.is_none()),
            other => panic!("unexpected disposition {other:?}"),
        }
    }
    let agents = daemon.read(|s| {
        s.rows::<v1::Agent>()
            .values()
            .any(|agent| agent.thread_id == thread.id)
    });
    assert!(
        !agents,
        "an imported snapshot is never a runnable ledger entry"
    );
    assert_eq!(
        tree_state(source.path()),
        before,
        "the snapshot's bytes, mtimes and directory entries are untouched"
    );
    shutdown(daemon);
}

#[tokio::test]
async fn t3_code_aliases_and_a_direct_db_path_resolve_to_the_same_flavor() {
    let (_dir, daemon) = seeded("import-t3-alias");
    let source = TestDir::new("import-t3-alias-src");
    let root = t3_snapshot(source.path(), false);
    for alias in ["umcode", "t3"] {
        let id = import_id(&preview_as(&daemon, &owner(), alias, &root).await);
        let manifest = manifest_of(&daemon, &id).await;
        assert_eq!(manifest.source_ref.expect("source").kind, "t3_code");
        assert_accepted(&stage(&daemon, &id).await);
    }
    let db = under(&root, "statev2.sqlite");
    let id = import_id(&preview_as(&daemon, &owner(), "t3_code", &db).await);
    let items = dispositions(&daemon, &id);
    assert_eq!(
        items.get(&format!("{db}#thread:t-ok")),
        Some(&v1::ImportItemDisposition::New)
    );
    assert!(
        items.keys().all(|path| !path.contains("#mcp:")),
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
         INSERT INTO projection_threads VALUES ('legacy', 'legacy');
         INSERT INTO projection_thread_messages VALUES ('a', 'legacy', 'user', 'old schema question', '1'),
           ('b', 'legacy', 'assistant', 'old schema answer', '2');",
    )
    .expect("old schema");
    drop(conn);
    let root = canonical(&old);
    let (_, committed) = import_snapshot(&daemon, "t3_code", &root, None).await;
    assert_accepted(&committed);
    let texts = thread_texts(&daemon, &committed.result.expect("thread").id);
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

    let dirty_wal = source.path().join("dirty-wal");
    std::fs::create_dir_all(&dirty_wal).expect("dir");
    let root = t3_snapshot(&dirty_wal, true);
    std::fs::write(
        dirty_wal.join("statev2.sqlite-wal"),
        b"uncheckpointed frames",
    )
    .expect("wal");
    assert_rejected(
        &preview_as(&daemon, &owner(), "t3_code", &root).await,
        IssueCode::InvalidArgument,
    );

    let shm = source.path().join("shm");
    std::fs::create_dir_all(&shm).expect("dir");
    let root = t3_snapshot(&shm, true);
    std::fs::write(shm.join("statev2.sqlite-shm"), b"").expect("shm");
    assert_rejected(
        &preview_as(&daemon, &owner(), "t3_code", &root).await,
        IssueCode::InvalidArgument,
    );

    let journal = source.path().join("journal");
    std::fs::create_dir_all(&journal).expect("dir");
    let root = t3_snapshot(&journal, false);
    std::fs::write(journal.join("statev2.sqlite-journal"), b"hot journal").expect("journal");
    assert_rejected(
        &preview_as(&daemon, &owner(), "t3_code", &root).await,
        IssueCode::InvalidArgument,
    );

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
        let (id, committed) = import_snapshot(&daemon, "t3_code", &root, None).await;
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

    #[cfg(all(
        target_os = "linux",
        any(target_env = "gnu", target_env = "musl"),
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    {
        let held = source.path().join("held-wal");
        std::fs::create_dir_all(&held).expect("dir");
        let root = t3_snapshot(&held, true);
        let holder = rusqlite::Connection::open(held.join("statev2.sqlite")).expect("holder");
        holder
            .execute_batch("PRAGMA locking_mode = EXCLUSIVE; BEGIN EXCLUSIVE;")
            .expect("exclusive wal lock");
        assert!(
            !held.join("statev2.sqlite-shm").exists(),
            "exclusive WAL locking keeps no -shm, so only the lock probe can see the writer"
        );
        assert_rejected(
            &preview_as(&daemon, &owner(), "t3_code", &root).await,
            IssueCode::InvalidArgument,
        );
        holder.execute_batch("ROLLBACK;").expect("release");
        drop(holder);
    }

    let locked = source.path().join("locked");
    std::fs::create_dir_all(&locked).expect("dir");
    let root = t3_snapshot(&locked, false);
    let writer = rusqlite::Connection::open(locked.join("statev2.sqlite")).expect("writer");
    writer
        .execute_batch("BEGIN EXCLUSIVE;")
        .expect("exclusive lock");
    assert_rejected(
        &preview_as(&daemon, &owner(), "t3_code", &root).await,
        IssueCode::InvalidArgument,
    );
    writer.execute_batch("ROLLBACK;").expect("release");
    drop(writer);
    shutdown(daemon);
}

fn claude_line(role: &str, text: &str) -> String {
    serde_json::json!({"type": role, "message": {"role": role, "content": [{"type": "text", "text": text}]}})
        .to_string()
}

/// `~/.claude`-shaped snapshot: two projects, a live one, an unsupported-only one and MCP defs.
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
        r#"{"mcpServers":{"fs":{"command":"mcp-fs","args":["--api-key","claudemcpleak987654"],"env":{"K":"v"}}},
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
    assert_eq!(source_kind_column(&daemon, &id), "session");
    use v1::ImportItemDisposition::{New, Skipped};
    let expected: std::collections::BTreeMap<String, v1::ImportItemDisposition> = [
        (under(&p1, "a.jsonl"), New),
        (under(&p1, "b.jsonl"), New),
        (under(&p1, "c.jsonl"), Skipped),
        (under(&p1, "d.jsonl"), Skipped),
        (under(&root, "projects/-work-live/e.jsonl"), Skipped),
        (format!("{}#mcp:fs", under(&root, ".claude.json")), New),
        (
            format!("{}#mcp:/work/app:db", under(&root, ".claude.json")),
            New,
        ),
    ]
    .into_iter()
    .collect();
    assert_eq!(dispositions(&daemon, &id), expected);
    assert_accepted(&stage(&daemon, &id).await);
    let committed = commit(&daemon, &id).await;
    assert_accepted(&committed);
    let joined = thread_texts(&daemon, &committed.result.expect("thread").id).join("\n");
    for kept in [
        "claude question",
        "claude answer",
        "legacy shape question",
        "mcp-fs",
        "db.example",
    ] {
        assert!(joined.contains(kept), "{kept} missing: {joined}");
    }
    for leaked in [
        "claudeleak123456789",
        "claudemcpleak987654",
        "hdrleak7777777",
        "in flight question",
        "partial",
        "locked question",
    ] {
        assert!(!joined.contains(leaked), "{leaked} leaked: {joined}");
    }
    assert!(
        joined.contains("\"disabled\":true") && joined.contains("\"inert\":true"),
        "{joined}"
    );
    assert_eq!(tree_state(source.path()), before);

    let single = under(&p1, "a.jsonl");
    let id = import_id(&preview_as(&daemon, &owner(), "claude", &single).await);
    let manifest = manifest_of(&daemon, &id).await;
    assert_eq!(manifest.source_ref.expect("source").kind, "claude_code");
    assert_eq!(
        dispositions(&daemon, &id),
        [(single.clone(), v1::ImportItemDisposition::Duplicate)]
            .into_iter()
            .collect(),
        "the same session file was already copied by the directory import of this flavor"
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
    use v1::ImportItemDisposition::{New, Skipped};
    let expected: std::collections::BTreeMap<String, v1::ImportItemDisposition> = [
        (under(&day, "rollout-a.jsonl"), New),
        (under(&day, "rollout-b.jsonl"), New),
        (under(&day, "rollout-c.jsonl"), Skipped),
        (under(&day, "rollout-d.jsonl"), Skipped),
        (under(&root, "sessions/legacy.jsonl"), New),
        (under(&root, "sessions/live-legacy.jsonl"), Skipped),
        (under(&root, "sessions/live-meta.jsonl"), Skipped),
        (under(&root, "sessions/partial.jsonl"), Skipped),
        (under(&root, "sessions/fn-live.jsonl"), Skipped),
        (under(&root, "sessions/legacy-live-msg.jsonl"), Skipped),
        (format!("{}#mcp:docs", under(&root, "config.toml")), New),
        (
            format!("{}#mcp:remote.api", under(&root, "config.toml")),
            New,
        ),
    ]
    .into_iter()
    .collect();
    assert_eq!(dispositions(&daemon, &id), expected);
    assert_accepted(&stage(&daemon, &id).await);
    let committed = commit(&daemon, &id).await;
    assert_accepted(&committed);
    let joined = thread_texts(&daemon, &committed.result.expect("thread").id).join("\n");
    for kept in [
        "codex question",
        "codex answer",
        "event only question",
        "event only answer",
        "legacy codex question",
        "legacy codex answer",
        "docs-mcp",
        "remote.example",
    ] {
        assert!(joined.contains(kept), "{kept} missing: {joined}");
    }
    for leaked in [
        "duplicate event",
        "executing question",
        "legacy live question",
        "meta live question",
        "partial codex",
        "tool live question",
        "legacy message question",
        "legacy streaming answer",
        "sk-codexleak1234567890",
        "tomlpassleak555",
        "ghp_tomlenvleak1234567",
        "tomlbearerleak4444",
        "tomlheaderleak3333",
        "not-an-mcp",
    ] {
        assert!(!joined.contains(leaked), "{leaked} leaked: {joined}");
    }
    assert!(joined.contains("\"enabled\":false"), "{joined}");
    assert_eq!(tree_state(source.path()), before);

    for alias in ["codex_cli", "codex"] {
        let single = under(&day, "rollout-c.jsonl");
        let id = import_id(&preview_as(&daemon, &owner(), alias, &single).await);
        assert_eq!(
            manifest_of(&daemon, &id)
                .await
                .source_ref
                .expect("source")
                .kind,
            "codex"
        );
        assert_eq!(
            dispositions(&daemon, &id),
            [(single, Skipped)].into_iter().collect()
        );
        assert_accepted(&stage(&daemon, &id).await);
        let empty = commit(&daemon, &id).await;
        assert_accepted(&empty);
        assert_eq!(
            empty.result.expect("manifest").kind,
            "imports",
            "an import with nothing eligible creates no thread"
        );
        assert_eq!(import_thread_rows(&daemon, &id), 0);
    }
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
    let joined = thread_texts(&daemon, &committed.result.expect("thread").id).join("\n");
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
        ("claude", source.path().join("cert.pem")),
        ("t3", source.path().join(".env")),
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
    let source = TestDir::new("import-fingerprint-src");
    let root = codex_snapshot(source.path());
    let rollout = source.path().join("sessions/2026/12/01/rollout-a.jsonl");

    let id = import_id(&preview_as(&daemon, &owner(), "codex", &root).await);
    bump_mtime(&rollout);
    bump_mtime(source.path());
    assert_accepted(&stage(&daemon, &id).await);
    bump_mtime(&rollout);
    assert_accepted(&commit(&daemon, &id).await);

    let original = std::fs::read_to_string(&rollout).expect("rollout");
    let id = import_id(&preview_as(&daemon, &owner(), "codex", &root).await);
    std::fs::write(
        &rollout,
        original.replace("codex answer", "codex answer v2"),
    )
    .expect("mutate");
    assert_rejected(&stage(&daemon, &id).await, IssueCode::RevisionConflict);

    let id = import_id(&preview_as(&daemon, &owner(), "codex", &root).await);
    assert_accepted(
        &stage_as(
            &daemon,
            &owner(),
            &id,
            1,
            Some(v1::DuplicatePolicy::KeepBoth),
        )
        .await,
    );
    std::fs::write(
        &rollout,
        original.replace("codex answer", "codex answer v3"),
    )
    .expect("mutate");
    assert_rejected(&commit(&daemon, &id).await, IssueCode::RevisionConflict);
    assert_eq!(import_thread_rows(&daemon, &id), 0);

    let t3 = TestDir::new("import-fingerprint-t3");
    let t3_root = t3_snapshot(t3.path(), false);
    let db = t3.path().join("statev2.sqlite");
    let id = import_id(&preview_as(&daemon, &owner(), "t3_code", &t3_root).await);
    bump_mtime(&db);
    assert_accepted(&stage(&daemon, &id).await);
    let conn = rusqlite::Connection::open(&db).expect("mutate db");
    conn.execute(
        "UPDATE projection_thread_messages SET text = 'v1 answer edited' WHERE message_id = 'm2'",
        [],
    )
    .expect("edit row");
    drop(conn);
    assert_rejected(&commit(&daemon, &id).await, IssueCode::RevisionConflict);
    assert_eq!(import_thread_rows(&daemon, &id), 0);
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
    assert_eq!(summary.source_path, format!("{root}#skipped:over_limit:5"));
    assert_eq!(disposition_of(summary), v1::ImportItemDisposition::Skipped);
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
        thread_texts(&daemon, &committed.result.expect("thread").id).len(),
        500
    );

    let big = TestDir::new("import-caps-big");
    let huge = format!(
        "{}\n{}\n",
        claude_line("user", "small question"),
        claude_line("assistant", &"x".repeat(4 * 1024 * 1024 + 16))
    );
    std::fs::write(big.path().join("huge.jsonl"), huge).expect("huge");
    let huge_path = under(&canonical(big.path()), "huge.jsonl");
    let id = import_id(&preview_as(&daemon, &owner(), "claude_code", &huge_path).await);
    assert_eq!(
        dispositions(&daemon, &id),
        [(
            format!("{huge_path}#skipped:record_too_large"),
            v1::ImportItemDisposition::Skipped
        )]
        .into_iter()
        .collect()
    );

    let wide = TestDir::new("import-caps-wide");
    let chunk = "lorem ipsum ".repeat(65536 / 12);
    for n in 0..3 {
        let lines: String = (0..15)
            .map(|_| claude_line("user", &chunk) + "\n")
            .collect();
        std::fs::write(wide.path().join(format!("w{n}.jsonl")), lines).expect("wide");
    }
    let wide_root = canonical(wide.path());
    let id = import_id(&preview_as(&daemon, &owner(), "claude_code", &wide_root).await);
    use v1::ImportItemDisposition::{New, Skipped};
    assert_eq!(
        dispositions(&daemon, &id),
        [
            (under(&wide_root, "w0.jsonl"), New),
            (under(&wide_root, "w1.jsonl"), New),
            (
                format!("{wide_root}#skipped:preview_bytes_limit:1"),
                Skipped
            ),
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
    let (first, committed) = import_snapshot(&daemon, "codex", &root, None).await;
    assert_accepted(&committed);
    let rows = import_thread_rows(&daemon, &first);
    assert!(rows > 0);

    let skip = import_id(&preview_as(&daemon, &owner(), "codex", &root).await);
    let manifest = manifest_of(&daemon, &skip).await;
    assert_eq!(
        manifest.duplicate_count, 5,
        "every importable item is a duplicate"
    );
    assert!(dispositions(&daemon, &skip).values().all(|d| matches!(
        d,
        v1::ImportItemDisposition::Duplicate | v1::ImportItemDisposition::Skipped
    )));
    assert_accepted(&stage_as(&daemon, &owner(), &skip, 1, Some(v1::DuplicatePolicy::Skip)).await);
    let skipped = commit(&daemon, &skip).await;
    assert_accepted(&skipped);
    assert_eq!(skipped.result.expect("manifest").kind, "imports");
    assert_eq!(import_thread_rows(&daemon, &skip), 0);
    assert!(
        dispositions(&daemon, &skip)
            .values()
            .all(|d| *d == v1::ImportItemDisposition::Skipped)
    );

    let (both, kept) =
        import_snapshot(&daemon, "codex", &root, Some(v1::DuplicatePolicy::KeepBoth)).await;
    assert_accepted(&kept);
    assert_eq!(
        import_thread_rows(&daemon, &both),
        rows,
        "keep-both copies again"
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
            [(file.clone(), v1::ImportItemDisposition::New)]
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
    let phone = Actor::device("principal-owner", ids::DEVICE_PHONE);

    let previewed = import_id(&preview_as(&daemon, &owner(), "t3_code", &root).await);
    assert_accepted(&cancel_as(&daemon, &owner(), &previewed, 1).await);
    let staged = import_id(&preview_as(&daemon, &owner(), "t3_code", &root).await);
    assert_accepted(&stage(&daemon, &staged).await);
    assert_accepted(&cancel_as(&daemon, &owner(), &staged, 2).await);
    assert_eq!(state(&daemon, &staged), "cancelled");
    assert_eq!(
        import_thread_rows(&daemon, &previewed) + import_thread_rows(&daemon, &staged),
        0
    );

    let (id, committed) = import_snapshot(&daemon, "t3_code", &root, None).await;
    assert_accepted(&committed);
    let thread = committed.result.expect("thread");
    assert_rejected(
        &remove_as(&daemon, &phone, Some(thread.clone()), 3).await,
        IssueCode::NotFound,
    );
    let service = AkortService::new(daemon.clone());
    let phone_rows = service
        .list_transcript(phone_request(v1::ListTranscriptRequest {
            window: transcript_window(None),
            ..Default::default()
        }))
        .await
        .expect("phone transcript")
        .into_inner()
        .rows;
    assert!(phone_rows.iter().all(|item| item.thread_id != thread.id));
    let owner_rows = service
        .list_transcript(owner_request(
            &daemon,
            v1::ListTranscriptRequest {
                window: transcript_window(Some(&thread.id)),
                ..Default::default()
            },
        ))
        .await
        .expect("owner transcript")
        .into_inner()
        .rows;
    assert_eq!(owner_rows.len(), import_thread_rows(&daemon, &id));

    let (thread_id, extra) = (thread.id.clone(), format!("{}-local", thread.id));
    daemon
        .host(move |tx| {
            tx.put(v1::TranscriptItem {
                r#ref: Some(v1::Ref {
                    kind: "transcript".into(),
                    id: extra,
                    revision: 1,
                    ..Default::default()
                }),
                thread_id,
                ordinal: 99,
                ..Default::default()
            });
            Ok(())
        })
        .await
        .expect("host")
        .expect("newer local work");
    assert_rejected(&remove(&daemon, &thread).await, IssueCode::GateBlocked);
    assert_eq!(state(&daemon, &id), "committed");

    let (id, committed) = import_snapshot(
        &daemon,
        "t3_code",
        &root,
        Some(v1::DuplicatePolicy::KeepBoth),
    )
    .await;
    let thread = committed.result.expect("thread");
    assert_accepted(&remove(&daemon, &thread).await);
    assert_eq!(state(&daemon, &id), "removed");
    assert_eq!(import_thread_rows(&daemon, &id), 0);
    assert!(source.path().join("statev2.sqlite").is_file());
    shutdown(daemon);
}
