//! The `DispatchBranch` ledger route.

use std::sync::Arc;
use std::time::Duration;

use super::DaemonHost;
use crate::error::Rejection;
use crate::mesh::DispatchState;
use crate::mesh::dispatch::test_support::*;
use crate::mesh::dispatch::{DispatcherConfig, S8EditFence, boot_reconcile, install};
use crate::mesh_rpc::service::dispatch_branch;
use crate::v1::{self, IssueCode};

#[tokio::test]
#[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner"]
async fn ledger_route_refuses_until_the_origin_is_ready() {
    let host = DaemonHost::new();
    let fx = host.attach(Fixture::new_on(&host.host, None).await);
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
