//! `RunRemoteCommand` end to end: the receipt, the reservation and the one exec.

use std::path::PathBuf;
use std::time::Duration;

use rusqlite::params;
use tonic::Status;

use super::{DaemonHost, OnDaemon};
use crate::error::issue;
use crate::mesh::failpoint::Point;
use crate::mesh::lane_process::ProcLedger;
use crate::mesh::remote_command::test_support::*;
use crate::mesh::remote_command::{
    MAX_ATTACHED_COMMANDS, STATE_EXEC_RESERVED, STATE_EXITED, STATE_FAILED, STATE_RUNNING,
};
use crate::mesh::{ProcIdentity, ProcState, peer_lane};
use crate::mesh_rpc::remote_command::run_remote_command;
use crate::v1::{self, IssueCode};

type Served = OnDaemon<Fx>;

async fn fixture() -> Served {
    let host = DaemonHost::new();
    let fx = fixture_on(&host.host).await;
    host.attach(fx)
}

/// Reserves `command_id` and stops before the claim, as a crash right after `exec_reserved` would.
async fn reserve_only(fx: &Served, command_id: &str) -> v1::RunRemoteCommandRequest {
    fx.daemon
        .mesh()
        .failpoints()
        .crash(Point::RemoteCommandAfterExecReserve);
    let request = command(fx, ORIGIN, command_id, 3);
    let spec = request.get_ref().clone();
    assert!(
        run_remote_command(&fx.daemon, request).await.is_err(),
        "stopped after the reservation"
    );
    assert_eq!(
        state(fx, command_id).await.as_deref(),
        Some(STATE_EXEC_RESERVED)
    );
    spec
}

async fn rows(fx: &Fx) -> i64 {
    fx.daemon
        .query_ledger(|sql| {
            Ok(sql.query_row("SELECT COUNT(*) FROM remote_commands", [], |r| r.get(0))?)
        })
        .await
        .expect("count")
}

fn is_rejected(receipt: &v1::Receipt, code: IssueCode) -> bool {
    receipt.phase == Some(v1::ReceiptPhase::Rejected as i32)
        && receipt.issue.as_ref().and_then(|issue| issue.code) == Some(code as i32)
}

fn identity(state: ProcState) -> ProcIdentity {
    ProcIdentity {
        cgroup_path: PathBuf::from("/sys/fs/cgroup/akortd-runs/run-cmd-c1"),
        shim_pid: None,
        start_identity: None,
        boot_id: "fake-boot-0".into(),
        state,
        exited_at_ms: None,
    }
}

#[tokio::test]
async fn the_route_refuses_wrong_peer_stale_fence_revoked_pin_and_foreign_request_ids() {
    let fx = fixture().await;
    let code = |result: Result<v1::Receipt, Status>| result.map(|_| ()).map_err(|s| s.code());
    assert_eq!(
        code(run_remote_command(&fx.daemon, command(&fx, OTHER, "c1", 3)).await),
        Err(tonic::Code::PermissionDenied),
        "a pinned peer that is not the dispatch's origin"
    );
    assert_eq!(
        code(run_remote_command(&fx.daemon, command(&fx, ORIGIN, "c1", 2)).await),
        Err(tonic::Code::PermissionDenied),
        "a stale dispatch fence"
    );
    let mut forged = command(&fx, ORIGIN, "c1", 3);
    forged.get_mut().meta = meta(&fx.daemon, ORIGIN, akort_proto::new_request_id());
    assert_eq!(
        code(run_remote_command(&fx.daemon, forged).await),
        Err(tonic::Code::InvalidArgument),
        "a request id not derived from the command id"
    );
    fx.daemon
        .host(|tx| crate::mesh::revoke_peer_pin(tx, ORIGIN))
        .await
        .expect("host")
        .expect("revoke");
    assert!(
        run_remote_command(&fx.daemon, command(&fx, ORIGIN, "c1", 3))
            .await
            .is_err(),
        "a revoked pin"
    );
    assert_eq!(rows(&fx).await, 0, "no refusal reserved anything");
}

#[tokio::test]
async fn a_retry_replays_its_receipt_and_never_reserves_twice() {
    let fx = fixture().await;
    let first = run_remote_command(&fx.daemon, command(&fx, ORIGIN, "c1", 3))
        .await
        .expect("reserved");
    let again = run_remote_command(&fx.daemon, command(&fx, ORIGIN, "c1", 3))
        .await
        .expect("replayed");
    assert_eq!(first.result, again.result);
    assert_eq!(rows(&fx).await, 1);
}

#[tokio::test]
async fn a_conflicting_request_for_a_reserved_command_never_execs_its_argv() {
    let fx = fixture().await;
    let reserved = reserve_only(&fx, "c1").await;
    let mut conflicting = command(&fx, ORIGIN, "c1", 3);
    conflicting.get_mut().argv = vec!["/bin/sh".into(), "-c".into(), "exit 9".into()];
    let forged = conflicting.get_ref().clone();
    let refused = run_remote_command(&fx.daemon, conflicting)
        .await
        .expect("the replayed refusal");
    assert!(is_rejected(&refused, IssueCode::IdempotencyConflict));
    assert_eq!(
        state(&fx, "c1").await.as_deref(),
        Some(STATE_EXEC_RESERVED),
        "a refused request never reaches the claim"
    );
    assert_eq!(
        claim(&fx, &forged).await,
        None,
        "only the reserved digest claims"
    );
    assert_eq!(
        claim(&fx, &reserved).await,
        Some(reserved.argv.clone()),
        "the claim execs the persisted spec"
    );
}

#[tokio::test]
async fn a_replayed_receipt_after_lease_release_never_execs() {
    let fx = fixture().await;
    let reserved = reserve_only(&fx, "c1").await;
    fx.daemon
        .host(|tx| {
            tx.remove::<v1::Lease>("lease-d1");
            Ok(())
        })
        .await
        .expect("host")
        .expect("release");
    let replayed = run_remote_command(&fx.daemon, command(&fx, ORIGIN, "c1", 3))
        .await
        .expect("the receipt replays");
    assert_eq!(replayed.phase, Some(v1::ReceiptPhase::Accepted as i32));
    assert_eq!(
        state(&fx, "c1").await.as_deref(),
        Some(STATE_EXEC_RESERVED),
        "a replay after the lease is released never claims"
    );
    assert_eq!(claim(&fx, &reserved).await, None);
}

#[tokio::test]
async fn a_handler_dropped_after_the_claim_commits_never_strands_the_run() {
    let fx = fixture().await;
    let points = fx.daemon.mesh().failpoints();
    let barrier = points.barrier(Point::RemoteCommandAfterExecClaim);
    let handler = {
        let daemon = fx.daemon.clone();
        let request = command(&fx, ORIGIN, "c1", 3);
        tokio::spawn(async move { run_remote_command(&daemon, request).await })
    };
    barrier.reached().await;
    let live = attached_commands(&fx.daemon, "d1");
    handler.abort();
    assert!(handler.await.expect_err("dropped").is_cancelled());
    points.clear(Point::RemoteCommandAfterExecClaim);
    barrier.release();
    if let Some(mut live) = live {
        live.wait_for(|live| *live == 0).await.ok();
    }
    assert_eq!(
        state(&fx, "c1").await.as_deref(),
        Some(STATE_FAILED),
        "the daemon-owned launch settled the claimed run (no lane host here, so a proven non-exec)"
    );
    let replayed = run_remote_command(&fx.daemon, command(&fx, ORIGIN, "c1", 3))
        .await
        .expect("the receipt replays");
    assert_eq!(replayed.phase, Some(v1::ReceiptPhase::Accepted as i32));
    assert_eq!(state(&fx, "c1").await.as_deref(), Some(STATE_FAILED));
    assert_eq!(rows(&fx).await, 1);
}

#[tokio::test]
async fn a_command_cannot_spawn_after_the_lane_leaves_running() {
    let fx = fixture().await;
    let claimed = reserve_only(&fx, "c1").await;
    let waiting = reserve_only(&fx, "c3").await;
    assert!(claim(&fx, &claimed).await.is_some());
    set_lane(&fx, "returning").await;

    assert_eq!(
        claim(&fx, &waiting).await,
        None,
        "admission closed for the claim"
    );
    assert!(
        ledger(&fx, "c1")
            .record(&identity(ProcState::Spawning))
            .await
            .is_err(),
        "a claimed run cannot record a process once its lane left running"
    );
    let recorded: Option<String> = fx
        .daemon
        .query_ledger(|sql| {
            Ok(sql.query_row(
                "SELECT sandbox_cgroup_path FROM remote_commands WHERE command_id = 'c1'",
                [],
                |r| r.get(0),
            )?)
        })
        .await
        .expect("row");
    assert_eq!(recorded, None, "no cgroup is ever created for it");
    let refused = run_remote_command(&fx.daemon, command(&fx, ORIGIN, "c2", 3))
        .await
        .expect("receipt");
    assert!(is_rejected(&refused, IssueCode::GateBlocked));
    assert_eq!(state(&fx, "c2").await, None, "nothing new is reserved");
}

#[tokio::test]
async fn the_gate_record_holds_g3_and_refuses_a_lapsed_lane_lease() {
    let fx = fixture().await;
    let request = reserve_only(&fx, "c1").await;
    assert!(claim(&fx, &request).await.is_some());
    let ledger = ledger(&fx, "c1");
    ledger
        .record(&identity(ProcState::Spawning))
        .await
        .expect("spawning");
    ledger
        .record(&identity(ProcState::Gated))
        .await
        .expect("gated");
    let gate = peer_lane::dispatch_gate(&fx.daemon, "d1").expect("gate");
    let permit = ledger
        .release_gate(&identity(ProcState::Running))
        .await
        .expect("permit");
    assert_eq!(permit.lease_until_ms, Some(LANE_LEASE));
    assert!(gate.try_lock().is_err(), "the permit holds G3");
    drop(permit);
    assert!(gate.try_lock().is_ok());

    fx.clock.advance(Duration::from_secs(3_600));
    assert!(
        ledger
            .release_gate(&identity(ProcState::Running))
            .await
            .is_err(),
        "the gate record needs an unexpired lane lease"
    );
    ledger
        .record(&ProcIdentity {
            exited_at_ms: Some(T0),
            ..identity(ProcState::Exited)
        })
        .await
        .expect("the exit record is unconditional");
}

#[tokio::test]
async fn reserve_exec_refuses_past_the_attached_cap() {
    let fx = fixture().await;
    fx.daemon
        .host(|tx| {
            for n in 0..=MAX_ATTACHED_COMMANDS {
                let state = match n {
                    0 => STATE_EXITED,
                    n if n % 2 == 0 => STATE_RUNNING,
                    _ => STATE_EXEC_RESERVED,
                };
                tx.sql()
                    .execute(
                        "INSERT INTO remote_commands (command_id, mission_id, lane_id, peer_env_id, owner_epoch,
                           dispatch_fence, lease_id, lease_fence, state, updated_cursor, dispatch_id, slot_claim)
                         VALUES (?1, '', 'l1', ?2, 1, 3, 'lease-d1', 1, ?3, 0, 'd1', ?4)",
                        params![format!("seed-{n}"), ORIGIN, state, SLOT],
                    )
                    .map_err(|_| issue(IssueCode::InvalidArgument))?;
            }
            Ok(())
        })
        .await
        .expect("host")
        .expect("seed");
    let refused = run_remote_command(&fx.daemon, command(&fx, ORIGIN, "c-over", 3))
        .await
        .expect("receipt");
    assert!(is_rejected(&refused, IssueCode::GateBlocked));
    assert_eq!(
        refused.issue.as_ref().map(|issue| issue.blocker_count),
        Some(Some(MAX_ATTACHED_COMMANDS as u64))
    );
    assert_eq!(state(&fx, "c-over").await, None);

    fx.daemon
        .host(|tx| {
            tx.sql()
                .execute(
                    "UPDATE remote_commands SET state = 'exited' WHERE command_id = 'seed-1'",
                    [],
                )
                .map_err(|_| issue(IssueCode::InvalidArgument))
        })
        .await
        .expect("host")
        .expect("finish one");
    reserve_only(&fx, "c-next").await;
}
