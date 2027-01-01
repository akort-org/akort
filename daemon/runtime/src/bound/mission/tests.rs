use std::fs;
use std::path::Path;
use std::sync::Arc;

use akort_daemon_kernel::test_support::TempDir;
use akort_daemon_plan_engine::plan_engine::pipelining::git::test_support::Repo;
use akort_daemon_workspace::docs;
use akort_daemon_workspace::harness::workspace::WorkspaceResolver;
use akort_proto::v1::{self, IssueCode, WorktreePolicy};

use super::admit_create_mission;
use crate::daemon::{Actor, AkortDaemon, DaemonConfig};

fn request(
    project_id: &str,
    policy: WorktreePolicy,
    target_folders: Vec<String>,
) -> v1::CreateMissionRequest {
    v1::CreateMissionRequest {
        meta: Some(v1::CommandMeta {
            target: Some(v1::Target {
                project_id: Some(project_id.to_owned()),
                ..Default::default()
            }),
            ..Default::default()
        }),
        goal: "ship it".to_owned(),
        runtime_mode: Some(v1::RuntimeMode::ApprovalRequired as i32),
        interaction_mode: Some(v1::InteractionMode::Default as i32),
        worktree_policy: Some(policy as i32),
        target_folders,
        ..Default::default()
    }
}

async fn daemon_with_project(
    state_dir: &Path,
    project_id: &str,
    workspace_dir: Option<&Path>,
    bound_repo: Option<&Path>,
) -> Arc<AkortDaemon> {
    let mut config = DaemonConfig::new(state_dir);
    if let Some(dir) = workspace_dir {
        let resolver = WorkspaceResolver::new([("ws-1".to_owned(), dir.to_path_buf())])
            .expect("workspace resolver");
        config = config.with_workspaces(Arc::new(resolver));
    }
    let daemon = AkortDaemon::open(config).expect("open daemon");
    let pid = project_id.to_owned();
    let has_ws = workspace_dir.is_some();
    let bound = bound_repo.map(|p| p.to_str().expect("utf8").to_owned());
    daemon
        .host(move |tx| {
            tx.put(v1::Project {
                r#ref: Some(tx.make_ref("projects", &pid, 1)),
                workspace_ref: has_ws.then(|| tx.make_ref("workspaces", "ws-1", 1)),
                ..Default::default()
            });
            if let Some(root) = bound {
                docs::bind_repo(tx, &pid, docs::REPO_BINDING_KIND, &root, None)?;
            }
            Ok(())
        })
        .await
        .expect("host")
        .expect("project setup");
    daemon
}

fn refusal_reason(rejection: &crate::error::Rejection) -> &str {
    rejection
        .issue()
        .provider
        .as_ref()
        .map(|provider| provider.reason_code.as_str())
        .unwrap_or("")
}

fn assert_refused(rejection: Option<crate::error::Rejection>, expected_folder: &str) {
    let rejection = rejection.expect("expected isolated mission refusal");
    assert_eq!(rejection.code(), Some(IssueCode::GateBlocked));
    let reason = refusal_reason(&rejection);
    assert!(
        reason.contains(expected_folder),
        "reason should name folder {expected_folder:?}: {reason:?}"
    );
    assert!(
        reason.to_ascii_lowercase().contains("shared"),
        "reason should name the shared option: {reason:?}"
    );
}

#[tokio::test]
async fn isolated_refuses_non_git_folder() {
    let state = TempDir::new("admit-non-git-state");
    let plain = TempDir::new("admit-non-git-folder");
    let canonical = fs::canonicalize(&plain.0).expect("canonical");
    let daemon = daemon_with_project(&state.0, "p1", Some(&canonical), None).await;
    let req = request("p1", WorktreePolicy::IsolatedPerLane, Vec::new());

    let admitted = admit_create_mission(&daemon, &Actor::owner(), &req).await;
    assert_refused(admitted.refusal, &canonical.display().to_string());
}

#[tokio::test]
async fn isolated_refuses_empty_repository_without_commits() {
    let state = TempDir::new("admit-empty-repo-state");
    let repo_dir = TempDir::new("admit-empty-repo");
    let status = std::process::Command::new("timeout")
        .args(["30", "git", "init", "-q", "-b", "main"])
        .current_dir(&repo_dir.0)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .status()
        .expect("git init");
    assert!(status.success());
    let canonical = fs::canonicalize(&repo_dir.0).expect("canonical");
    let daemon = daemon_with_project(&state.0, "p1", Some(&canonical), None).await;
    let req = request("p1", WorktreePolicy::IsolatedPerLane, Vec::new());

    let admitted = admit_create_mission(&daemon, &Actor::owner(), &req).await;
    assert_refused(admitted.refusal, &canonical.display().to_string());
}

#[tokio::test]
async fn isolated_refuses_multiple_target_folders() {
    let state = TempDir::new("admit-multi-state");
    let repo = Repo::new();
    let sub_a = repo.main().join("a");
    let sub_b = repo.main().join("b");
    fs::create_dir_all(&sub_a).expect("dir a");
    fs::create_dir_all(&sub_b).expect("dir b");
    let daemon = daemon_with_project(&state.0, "p1", Some(repo.main()), None).await;
    let a = sub_a.display().to_string();
    let b = sub_b.display().to_string();
    let req = request("p1", WorktreePolicy::IsolatedPerLane, vec![a.clone(), b]);

    let admitted = admit_create_mission(&daemon, &Actor::owner(), &req).await;
    assert_refused(admitted.refusal, &a);
}

#[tokio::test]
async fn isolated_refuses_linked_worktree() {
    let state = TempDir::new("admit-wt-state");
    let repo = Repo::new();
    let worktree = repo.worktree("feature");
    let canonical = fs::canonicalize(&worktree).expect("canonical");
    let daemon = daemon_with_project(&state.0, "p1", Some(&canonical), None).await;
    let req = request("p1", WorktreePolicy::IsolatedPerLane, Vec::new());

    let admitted = admit_create_mission(&daemon, &Actor::owner(), &req).await;
    assert_refused(admitted.refusal, &canonical.display().to_string());
}

#[tokio::test]
async fn isolated_refuses_folder_outside_bound_repository() {
    let state = TempDir::new("admit-outside-state");
    let bound = Repo::new();
    let other = Repo::new();
    let other_canonical = fs::canonicalize(other.main()).expect("canonical");
    let daemon = daemon_with_project(&state.0, "p1", Some(bound.main()), Some(bound.main())).await;
    let req = request(
        "p1",
        WorktreePolicy::IsolatedPerLane,
        vec![other_canonical.display().to_string()],
    );

    let admitted = admit_create_mission(&daemon, &Actor::owner(), &req).await;
    assert_refused(admitted.refusal, &other_canonical.display().to_string());
}

#[tokio::test]
async fn isolated_accepts_repository_and_subfolder() {
    let state = TempDir::new("admit-ok-state");
    let repo = Repo::new();
    let subfolder = repo.main().join("packages/app");
    fs::create_dir_all(&subfolder).expect("subfolder");

    let daemon = daemon_with_project(&state.0, "p1", Some(repo.main()), Some(repo.main())).await;
    let root_req = request("p1", WorktreePolicy::IsolatedPerLane, Vec::new());
    let admitted = admit_create_mission(&daemon, &Actor::owner(), &root_req).await;
    assert!(admitted.refusal.is_none(), "{:?}", admitted.refusal);

    let sub_state = TempDir::new("admit-sub-state");
    let sub_daemon =
        daemon_with_project(&sub_state.0, "p2", Some(&subfolder), Some(repo.main())).await;
    let sub_req = request("p2", WorktreePolicy::IsolatedPerLane, Vec::new());
    let sub_admitted = admit_create_mission(&sub_daemon, &Actor::owner(), &sub_req).await;
    assert!(sub_admitted.refusal.is_none(), "{:?}", sub_admitted.refusal);
}

#[tokio::test]
async fn shared_mission_is_never_checked() {
    let state = TempDir::new("admit-shared-state");
    let plain = TempDir::new("admit-shared-plain");
    let daemon = daemon_with_project(&state.0, "p1", Some(&plain.0), None).await;
    let req = request(
        "p1",
        WorktreePolicy::SharedCheckout,
        vec![
            plain.0.display().to_string(),
            plain.0.join("other").display().to_string(),
        ],
    );

    let admitted = admit_create_mission(&daemon, &Actor::owner(), &req).await;
    assert!(admitted.refusal.is_none(), "{:?}", admitted.refusal);
}

#[tokio::test]
async fn isolated_does_not_refuse_unresolvable_folder() {
    let state = TempDir::new("admit-unresolved-state");
    let daemon = daemon_with_project(&state.0, "p1", None, None).await;
    let req = request("p1", WorktreePolicy::IsolatedPerLane, Vec::new());
    let admitted = admit_create_mission(&daemon, &Actor::owner(), &req).await;
    assert!(admitted.refusal.is_none(), "{:?}", admitted.refusal);

    let missing = state.0.join("does-not-exist").display().to_string();
    let target_req = request("p1", WorktreePolicy::IsolatedPerLane, vec![missing]);
    let target_admitted = admit_create_mission(&daemon, &Actor::owner(), &target_req).await;
    assert!(
        target_admitted.refusal.is_none(),
        "{:?}",
        target_admitted.refusal
    );
}
