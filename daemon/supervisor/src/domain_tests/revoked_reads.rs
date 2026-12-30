use std::sync::{Arc, mpsc};
use std::time::Duration;

use akort_proto::v1;
use akort_rpc::v1::mission_service_server::MissionService;
use akort_rpc::v1::plan_service_server::PlanService;
use serde_json::json;
use tokio::sync::oneshot;
use tonic::{Request, Status};

use crate::daemon::test_support::revoked_reads::*;
use crate::daemon::test_support::{TempDir, live_target};
use crate::daemon::{Actor, AkortDaemon};
use crate::fixture::ids;
use crate::server::{AkortService, CREDENTIAL_HEADER, DEVICE_HEADER};
use crate::storage;

const DEADLINE: Duration = Duration::from_secs(60);

/// Every fixed site a paired device or the owner reaches.
const SITES: [&str; 9] = [
    "ListMilestoneRange",
    "ListBlockers",
    "GetLaneGate",
    "LaneInspect",
    "mcp lane_gate",
    "mcp lane_inspect",
    "ListRecoveryOutcomes",
    "GetReceipt",
    "GetUpdateStatus",
];

fn lane_target() -> v1::Target {
    v1::Target {
        node_id: Some(LANE.into()),
        ..live_target()
    }
}

fn from_phone<T>(message: T) -> Request<T> {
    let mut request = Request::new(message);
    let headers = [
        (DEVICE_HEADER, ids::DEVICE_PHONE),
        (CREDENTIAL_HEADER, ids::DEVICE_PHONE_CREDENTIAL),
    ];
    for (name, value) in headers {
        request
            .metadata_mut()
            .insert(name, value.parse().expect("header"));
    }
    request
}

async fn mcp(daemon: &AkortDaemon, tool: &str, args: serde_json::Value) -> Result<String, String> {
    crate::mcp::tools::dispatch_builtin_tool(daemon, &phone(), tool, args)
        .await
        .map(|result| result.payload.to_string())
        .map_err(|error| error.to_string())
}

/// The data one site answers with, without its cursor.
async fn read(daemon: Arc<AkortDaemon>, site: &'static str) -> Result<String, String> {
    let service = AkortService::new(daemon.clone());
    let shown = |status: Status| format!("{:?}: {}", status.code(), status.message());
    match site {
        "ListMilestoneRange" => service
            .list_milestone_range(from_phone(milestone(ids::MILESTONE_01)))
            .await
            .map(|response| format!("{:?}", response.into_inner().rows))
            .map_err(shown),
        "ListBlockers" => service
            .list_blockers(from_phone(lane_blockers("lane_triage")))
            .await
            .map(|response| format!("{:?}", response.into_inner().rows))
            .map_err(shown),
        "GetLaneGate" => service
            .get_lane_gate(from_phone(lane_target()))
            .await
            .map(|response| format!("{:?}", response.into_inner()))
            .map_err(shown),
        "LaneInspect" => service
            .lane_inspect(from_phone(lane_target()))
            .await
            .map(|response| format!("{:?}", response.into_inner()))
            .map_err(shown),
        "mcp lane_gate" => {
            let args = json!({ "action": "get_lane_gate", "node_id": LANE });
            mcp(&daemon, "akort.plan_manage", args).await
        }
        "mcp lane_inspect" => {
            let args = json!({ "action": "lane_inspect", "node_id": LANE });
            mcp(&daemon, "akort.plan_manage", args).await
        }
        "ListRecoveryOutcomes" => daemon
            .list_recovery_outcomes(&phone(), recovery_outcomes())
            .await
            .map(|response| response.remaining_unresolved.to_string())
            .map_err(shown),
        "GetReceipt" => daemon
            .get_receipt(&phone(), receipt_query(&phone()))
            .await
            .map(|response| format!("{:?}", response.lookup))
            .map_err(shown),
        "GetUpdateStatus" => daemon
            .read_update_status(&Actor::owner(), v1::GetUpdateStatusRequest::default())
            .await
            .map(|response| format!("{:?}", response.last_error))
            .map_err(shown),
        other => panic!("unknown site {other}"),
    }
}

async fn restore(daemon: &AkortDaemon) {
    daemon
        .host(|tx| {
            set_revoked(tx, false);
            rename_receipt(tx, QUERIED, PARKED)
        })
        .await
        .expect("host")
        .expect("restored");
}

struct Held {
    started: oneshot::Receiver<()>,
    release: mpsc::Sender<()>,
}

/// Queues a read that keeps its connection until released; it takes its place in line before this returns.
async fn hold(daemon: &Arc<AkortDaemon>) -> Held {
    let (start, started) = oneshot::channel();
    let (release, released) = mpsc::channel();
    let daemon = daemon.clone();
    let mut read = Box::pin(async move {
        daemon
            .query_ledger(move |_| {
                let _ = start.send(());
                released.recv_timeout(DEADLINE).expect("released");
                Ok(())
            })
            .await
    });
    let first = std::future::poll_fn(|cx| std::task::Poll::Ready(read.as_mut().poll(cx))).await;
    assert!(first.is_pending());
    tokio::spawn(read);
    Held { started, release }
}

#[derive(Clone, Copy, Debug)]
enum Commit {
    BeforeTheFirstRead,
    AfterTheFirstRead,
}

/// Runs `site` with the revoking commit on one side of its first ledger read; later reads always follow the commit.
async fn race(
    daemon: &Arc<AkortDaemon>,
    site: &'static str,
    commit: Commit,
    round: u64,
) -> Result<String, String> {
    let mut held = Vec::new();
    for _ in 0..storage::READERS {
        let mut one = hold(daemon).await;
        (&mut one.started).await.expect("a free connection");
        held.push(one);
    }
    let mut reading = Box::pin(read(daemon.clone(), site));
    let first = std::future::poll_fn(|cx| std::task::Poll::Ready(reading.as_mut().poll(cx))).await;
    assert!(first.is_pending(), "{site} waits for a connection");
    if let Commit::AfterTheFirstRead = commit {
        let next = hold(daemon).await;
        held.pop().expect("held").release.send(()).expect("release");
        next.started.await.expect("the first read has ended");
        held.push(Held {
            started: oneshot::channel().1,
            release: next.release,
        });
    }
    revoke_and_change(daemon, round).await;
    for one in held {
        one.release.send(()).expect("release");
    }
    tokio::time::timeout(DEADLINE, reading)
        .await
        .expect("answers")
}

#[tokio::test]
async fn a_read_racing_a_revocation_never_returns_what_was_committed_with_it() {
    let dir = TempDir::new("revoked-reads");
    let daemon = crate::domain_tests::open_seeded(&dir);
    seed(&daemon).await;
    let mut leaks = Vec::new();
    let mut round = 0;
    for commit in [Commit::BeforeTheFirstRead, Commit::AfterTheFirstRead] {
        for site in SITES {
            round += 1;
            let before = read(daemon.clone(), site).await.expect(site);
            let raced = race(&daemon, site, commit, round).await;
            let denied = read(daemon.clone(), site).await.expect_err(site);
            assert!(denied.contains("device revoked"), "{site}: {denied}");
            match raced {
                Err(refused) => assert_eq!(refused, denied, "{site} {commit:?}"),
                Ok(shown) if shown == before => {}
                Ok(_) => leaks.push(format!("{site} {commit:?}")),
            }
            daemon
                .host(|tx| {
                    set_revoked(tx, false);
                    Ok(())
                })
                .await
                .expect("host")
                .expect("readmitted");
            let after = read(daemon.clone(), site).await.expect(site);
            assert_ne!(after, before, "{site}: the commit changes the answer");
            restore(&daemon).await;
        }
    }
    assert!(
        leaks.is_empty(),
        "served rows committed with the revocation: {leaks:?}"
    );
    daemon.shutdown();
}
