//! Command admission into a peer lane that a boot could not prove stopped.

use std::time::Duration;

use tonic::Request;

use super::DaemonHost;
use crate::mesh::peer_lane::test_support::*;
use crate::mesh::peer_lane::{boot_reconcile, flush_outbox, renew_dispatch_lease_rpc};
use crate::mesh::remote_command;
use crate::mesh_rpc::remote_command::run_remote_command;
use crate::v1;

#[tokio::test]
#[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
async fn a_failed_command_recovery_closes_admission_and_the_tick_settles_once_proven() {
    let host = DaemonHost::new();
    let lanes = Lanes::new_on(&host.host, Some("exec sleep 600")).await;
    lanes.launch("d1", 1).await;
    until_state(&lanes, "d1", |state| state == "running").await;
    let slot_id = lanes.row("d1").await.1;
    let ghost = seed_ghost_command(&lanes).await;

    let lanes = host.attach(lanes.reopen());
    let _ = remote_command::boot_reconcile(&lanes.daemon).await;
    let report = boot_reconcile(&lanes.daemon).await.expect("reconcile");
    assert_eq!(report.unproven, vec!["d1".to_owned()]);
    assert!(report.settled.is_empty());
    let (state, proc_state, _, _, _) = lanes.settled_row("d1").await;
    assert_eq!(
        (state.as_str(), proc_state.as_deref()),
        ("stopping", Some("exited")),
        "the lane is proven exited; admission closed before readiness while its command is unproven"
    );
    assert!(lanes.owner_marker(&slot_id).exists(), "the slot is kept");
    assert_eq!(lanes.slot_released_at("d1").await, None);
    assert!(
        lanes.link.returns.lock().is_empty(),
        "no return is finalized"
    );

    let mut command = Request::new(v1::RunRemoteCommandRequest {
        meta: Some(v1::CommandMeta {
            client_request_id: remote_command::command_request_id(ORIGIN, "c-new"),
            device_id: format!("peer:{ORIGIN}"),
            target: Some(v1::Target {
                environment_id: lanes.daemon.environment_id().to_owned(),
                ..Default::default()
            }),
            ..Default::default()
        }),
        command_id: "c-new".into(),
        dispatch_id: "d1".into(),
        lane_id: "lane-1".into(),
        dispatch_fence: 1,
        lease_id: "lease-d1".into(),
        lease_fence: 1,
        command_label: "build".into(),
        argv: vec!["/bin/true".into()],
    });
    command.extensions_mut().insert(peer_ctx(ORIGIN));
    let admitted = run_remote_command(&lanes.daemon, command).await;
    assert!(
        admitted.as_ref().is_ok_and(|receipt| {
            receipt.issue.as_ref().and_then(|issue| issue.code)
                == Some(v1::IssueCode::GateBlocked as i32)
        }),
        "no command is admitted into a lane without a supervisor: {admitted:?}"
    );
    let launched: i64 = scalar(
        &lanes.daemon,
        "SELECT COUNT(*) FROM remote_commands WHERE command_id = 'c-new'",
    )
    .await;
    assert_eq!(launched, 0);
    let mut renewal = Request::new(lanes.renewal("d1", 1));
    renewal.extensions_mut().insert(peer_ctx(ORIGIN));
    assert_eq!(
        code(renew_dispatch_lease_rpc(&lanes.daemon, renewal).await),
        Err(tonic::Code::FailedPrecondition),
        "nor is its lease renewed"
    );

    flush_outbox(&lanes.daemon).await;
    assert!(
        lanes.owner_marker(&slot_id).exists(),
        "nor freed by the tick while the command is unproven"
    );
    assert_eq!(lanes.row("d1").await.0, "stopping");
    std::fs::create_dir(&ghost).expect("the command's cgroup is reachable again");
    let wait = async {
        let mut progress = lanes.lanes.progress();
        flush_outbox(&lanes.daemon).await;
        while lanes.slot_released_at("d1").await.is_none() {
            progress.changed().await.expect("progress");
            flush_outbox(&lanes.daemon).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(60), wait)
        .await
        .expect("the tick settles the lane once its command's exit is proven");
    assert_eq!(lanes.row("d1").await.0, "expired");
    let notice = lanes.ack("d1", 1).await;
    assert!(notice.exit_proven);
    assert!(!lanes.owner_marker(&slot_id).exists(), "the slot is freed");
}
