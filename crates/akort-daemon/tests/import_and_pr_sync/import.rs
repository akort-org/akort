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
