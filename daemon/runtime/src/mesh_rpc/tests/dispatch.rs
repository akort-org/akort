//! The `DispatchBranch` ledger route, and the roots the daemon's boot records for it.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use super::{DaemonHost, OnDaemon};
use crate::error::Rejection;
use crate::mesh::DispatchState;
use crate::mesh::dispatch::test_support::*;
use crate::mesh::dispatch::{
    Begin, DispatcherConfig, S8EditFence, begin_dispatch, boot_reconcile, install, mesh_cutover,
    resolve_dispatch_worktree,
};
use crate::mesh_rpc::service::dispatch_branch;
use crate::v1::{self, IssueCode};

async fn fixture() -> OnDaemon<Fixture> {
    let host = DaemonHost::new();
    let fixture = Fixture::new_on(&host.host, None).await;
    host.attach(fixture)
}

impl OnDaemon<Fixture> {
    fn reopen(self) -> Self {
        self.reopen_by(Fixture::reopen)
    }

    fn reopen_at(self, work: &str) -> Self {
        self.reopen_by(|fixture| fixture.reopen_at(work))
    }
}

#[tokio::test]
#[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner"]
async fn ledger_route_refuses_until_the_origin_is_ready() {
    let fx = fixture().await;
    let request = branch_request(&fx.repo, true);
    let route = |request: v1::DispatchBranchRequest| fx.tx(move |tx| dispatch_branch(tx, &request));
    let blocked = |result: Result<_, Rejection>| {
        assert_eq!(
            result.expect_err("not ready").code(),
            Some(IssueCode::GateBlocked)
        )
    };
    blocked(route(request.clone()).await);
    let lease = Duration::from_secs(600);
    let config = DispatcherConfig {
        edit_fence: Arc::new(S8EditFence),
        host: Some(fx.host()),
        lease,
        link: StubLink::new(false, false),
    };
    install(&fx.daemon, config).expect("install");
    blocked(route(request.clone()).await);
    boot_reconcile(&fx.daemon).await.expect("ready");
    let before = fx.daemon.mesh().clock().now_ms();
    let id = route(request.clone())
        .await
        .expect("staged")
        .result
        .expect("dispatch ref")
        .id;
    let row = fx.row(&id).await;
    assert_eq!(
        (
            row.state,
            row.fence,
            row.lane_id.as_str(),
            row.include_untracked
        ),
        (DispatchState::Staging, 1, LANE, true)
    );
    assert!(row.lease_expires_at_ms >= before + i64::try_from(lease.as_millis()).expect("ms"));
    uncertain(route(request).await);
}

#[tokio::test]
async fn writer_rechecks_relative_and_root_paths() {
    let fx = fixture().await;
    let state_repo = fx.root.0.join("state/wt");
    let work_repo = fx.root.0.join("data/work/wt");
    for repo in [&state_repo, &work_repo] {
        std::fs::create_dir_all(repo).expect("dir");
    }
    for (path, expected) in [
        (PathBuf::from("data/repo"), IssueCode::InvalidArgument),
        (
            std::fs::canonicalize(&state_repo).expect("state repo"),
            IssueCode::PermissionDenied,
        ),
        (
            std::fs::canonicalize(&work_repo).expect("work repo"),
            IssueCode::PermissionDenied,
        ),
    ] {
        let begin = fx.begin_with(LANE, &path);
        let refused = fx.tx(move |tx| begin_dispatch(tx, &begin)).await;
        assert_eq!(
            code(refused),
            Some(expected),
            "writer re-check for {}",
            path.display()
        );
    }
}

#[tokio::test]
async fn persisted_worktree_survives_reopen() {
    let fx = fixture().await;
    let request = v1::DispatchBranchRequest {
        meta: Some(v1::CommandMeta {
            target: Some(v1::Target {
                mission_id: Some(MISSION.into()),
                node_id: Some(LANE.into()),
                ..Default::default()
            }),
            ..Default::default()
        }),
        peer_env_id: PEER.into(),
        repo_id: "repo".into(),
        trust_profile: "default".into(),
        worktree_path: fx.repo.to_string_lossy().into_owned(),
        ..Default::default()
    };
    let id = fx
        .tx(move |tx| begin_dispatch(tx, &Begin::from_request(&request, 1_000_000)))
        .await
        .expect("staged")
        .dispatch_id;
    let fx = fx.reopen();
    let row = fx.row(&id).await;
    assert_eq!(row.worktree_path.as_deref(), fx.repo.to_str());
    let resolved = resolve_dispatch_worktree(&fx.daemon, &id)
        .await
        .expect("resolve");
    assert_eq!(resolved, fx.repo);
    assert_eq!(
        repo_common_dir(&resolved).expect("common"),
        fx.repo.join(".git")
    );
}

#[tokio::test]
async fn cutover_inspects_a_previous_work_root() {
    let fx = fixture().await;
    let claim = legacy_claim(&fx.root.0.join("data/work"));
    let fx = fx.reopen_at("data/work-b");
    let refused = refusal(mesh_cutover(&fx.daemon).await);
    assert_eq!(
        refused.fs_blockers,
        vec![claim.to_string_lossy().into_owned()],
        "root A's claim is found although the daemon now runs on root B"
    );
    assert_eq!(refused.total, 1);
}
