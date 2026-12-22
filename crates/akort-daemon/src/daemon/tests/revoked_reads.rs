use std::sync::mpsc;
use std::time::Duration;

use akort_proto::v1::mission_service_server::MissionService;
use akort_proto::v1::plan_service_server::PlanService;
use serde_json::json;
use tokio::sync::oneshot;
use tonic::{Code, Request};

use super::*;
use crate::server::{AkortService, CREDENTIAL_HEADER, DEVICE_HEADER};

const DEADLINE: Duration = Duration::from_secs(60);
const LANE: &str = ids::NODE_MAP_VIEW;
const RECOVERY: &str = "recovery-raced";
const PARKED: &str = "receipt-parked";
const QUERIED: &str = "receipt-queried";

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

fn unsupported<E>(_: E) -> crate::error::Rejection {
    crate::error::issue(v1::IssueCode::Unsupported)
}

fn phone() -> Actor {
    Actor::device("principal-owner", ids::DEVICE_PHONE)
}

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

fn from_agent<T>(bearer: &str, message: T) -> Request<T> {
    let mut request = Request::new(message);
    request
        .metadata_mut()
        .insert(CREDENTIAL_HEADER, bearer.parse().expect("header"));
    request
}

fn milestone(id: &str) -> v1::ListMilestoneRangeRequest {
    v1::ListMilestoneRangeRequest {
        milestone_id: id.into(),
        ..Default::default()
    }
}

fn lane_blockers(kind: &str) -> v1::ListBlockersRequest {
    v1::ListBlockersRequest {
        blockers: Some(v1::Ref {
            kind: kind.into(),
            id: LANE.into(),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn receipt_query(actor: &Actor) -> v1::ReceiptQuery {
    v1::ReceiptQuery {
        environment_id: ids::ENV_LOCAL.into(),
        device_id: actor.device.clone(),
        client_request_id: QUERIED.into(),
    }
}

fn recovery_outcomes() -> v1::ListRecoveryOutcomesRequest {
    v1::ListRecoveryOutcomesRequest {
        recovery_id: RECOVERY.into(),
        idempotency_key: "key".into(),
        page: None,
    }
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

/// Seeds the rows the sites read that the fixture lacks.
async fn seed(daemon: &AkortDaemon) {
    let submitted = akort_proto::new_request_id();
    let acquired = daemon
        .submit(
            &phone(),
            v1::AcquireLeaseRequest {
                meta: Some(v1::CommandMeta {
                    client_request_id: submitted.clone(),
                    target: Some(live_target()),
                    expected_revision: 0,
                    device_id: ids::DEVICE_PHONE.into(),
                }),
                resource_key: "compile".into(),
                holder_id: "holder-phone".into(),
                slots: 1,
                ..Default::default()
            },
        )
        .await
        .expect("submit");
    assert_eq!(acquired.phase, Some(v1::ReceiptPhase::Completed as i32));
    daemon
        .host(move |tx| {
            rename_receipt(tx, &submitted, PARKED)?;
            let batch =
                "INSERT INTO recovery_batches (recovery_id, revision, body) VALUES (?1, 1, x'')";
            tx.sql.execute(batch, [RECOVERY]).map_err(unsupported)?;
            let attempt =
                "INSERT INTO recovery_attempts VALUES (?1, 'key', 'owner', '', '', 0, 0, 1)";
            tx.sql.execute(attempt, [RECOVERY]).map_err(unsupported)?;
            Ok(())
        })
        .await
        .expect("host")
        .expect("seeded");
}

fn set_revoked(tx: &mut Tx, revoked: bool) {
    for id in [ids::DEVICE_PHONE, "desktop-local"] {
        let mut device = tx.get::<v1::Device>(id).cloned().unwrap_or(v1::Device {
            r#ref: Some(tx.make_ref("devices", id, 1)),
            ..Default::default()
        });
        device.revoked = revoked;
        tx.put(device);
    }
}

fn rename_receipt(tx: &mut Tx, from: &str, to: &str) -> Result<(), crate::error::Rejection> {
    let rename = "UPDATE receipts SET client_request_id = ?2 WHERE client_request_id = ?1";
    tx.sql.execute(rename, [from, to]).map_err(unsupported)?;
    Ok(())
}

/// One commit that revokes every caller and changes what every site answers.
async fn revoke_and_change(daemon: &AkortDaemon, round: u64) {
    daemon
        .host(move |tx| {
            set_revoked(tx, true);
            let mut lane = tx.get::<v1::PlanNode>(LANE).cloned().expect("lane");
            lane.revision += 1;
            tx.put(lane);
            tx.put(v1::Finding {
                r#ref: Some(tx.make_ref("findings", &format!("raced-{round}"), 1)),
                lane_id: LANE.into(),
                source_lane_id: LANE.into(),
                ..Default::default()
            });
            let archived = v1::ArchivedNode {
                milestone_id: ids::MILESTONE_01.into(),
                node_id: format!("raced-{round}"),
                range_ordinal: 100 + round,
                ..Default::default()
            };
            tx.sql
                .execute(
                    "INSERT INTO archived_plan_nodes (mission_id, node_id, milestone_id, range_ordinal, final_revision, body, archived_cursor)
                     VALUES (?1, ?2, ?3, ?4, 1, ?5, 1)",
                    rusqlite::params![
                        ids::MISSION_LIVE,
                        archived.node_id,
                        archived.milestone_id,
                        archived.range_ordinal as i64,
                        archived.encode_to_vec()
                    ],
                )
                .map_err(unsupported)?;
            tx.sql
                .execute("UPDATE recovery_attempts SET remaining_unresolved = remaining_unresolved + 1", [])
                .map_err(unsupported)?;
            rename_receipt(tx, PARKED, QUERIED)?;
            let update = json!({
                "revision": round + 1,
                "policy": { "auto_check": false, "auto_stage": false, "channel": 1, "drain_grace_secs": 60 },
                "phase": 1,
                "last_error": format!("raced-{round}"),
            });
            storage::set_meta(tx.sql, "updater.state.v1", &update.to_string()).map_err(unsupported)?;
            Ok(())
        })
        .await
        .expect("host")
        .expect("revoked");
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
    let daemon = open_seeded(&dir);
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

#[tokio::test]
async fn read_sql_authorized_reads_the_snapshot_that_authorized_its_token() {
    let dir = TempDir::new("revoked-sql-read");
    let daemon = open_seeded(&dir);
    let (agent, _) = auth_agent(
        &daemon,
        "tok-raced",
        "agent-w001",
        "implementer",
        ids::MISSION_LIVE,
    )
    .await;
    let scope = ReadScope::Plan {
        mission_id: Some(ids::MISSION_LIVE.into()),
        node_id: None,
    };
    let archived = |sql: &rusqlite::Connection| {
        sql.query_row("SELECT COUNT(*) FROM archived_plan_nodes", [], |row| {
            row.get::<_, i64>(0)
        })
        .map_err(DaemonError::from)
    };
    let before = daemon
        .read_sql_authorized(&agent, scope.clone(), archived)
        .await
        .expect("live token");

    let (start, started) = oneshot::channel();
    let (release, released) = mpsc::channel();
    let reading = tokio::spawn({
        let (daemon, agent, scope) = (daemon.clone(), agent.clone(), scope.clone());
        async move {
            daemon
                .read_sql_authorized(&agent, scope, move |sql| {
                    let _ = start.send(());
                    released.recv_timeout(DEADLINE).expect("released");
                    archived(sql)
                })
                .await
        }
    });
    started.await.expect("authorized");
    seed(&daemon).await;
    daemon
        .host(|tx| {
            let revoke = "UPDATE agent_tokens SET revoked = 1 WHERE token_id = 'tok-raced'";
            tx.sql.execute(revoke, []).map_err(unsupported)?;
            Ok(())
        })
        .await
        .expect("host")
        .expect("revoked");
    revoke_and_change(&daemon, 1).await;
    release.send(()).expect("release");
    let raced = reading
        .await
        .expect("join")
        .expect("authorized before the revocation");
    assert_eq!(raced, before);

    let denied = daemon
        .read_sql_authorized(&agent, scope, archived)
        .await
        .expect_err("revoked token");
    assert_eq!(
        (denied.code(), denied.message()),
        (Code::PermissionDenied, "agent token revoked or inactive")
    );
    let committed = daemon.query_ledger(archived).await.expect("count");
    assert_eq!(committed, before + 1);
    daemon.shutdown();
}

#[tokio::test]
async fn refusals_keep_their_codes_and_messages() {
    let dir = TempDir::new("revoked-codes");
    let daemon = open_seeded(&dir);
    seed(&daemon).await;
    let service = AkortService::new(daemon.clone());
    let refused = |status: Status| (status.code(), status.message().to_owned());
    let denied = |message: &str| (Code::PermissionDenied, message.to_owned());

    let (outsider, bearer) = auth_agent(
        &daemon,
        "tok-outsider",
        "agent-sr-root",
        "coordinator",
        ids::MISSION_SEARCH,
    )
    .await;
    let own_scope = v1::Target {
        node_id: Some(LANE.into()),
        environment_id: ids::ENV_LOCAL.into(),
        ..Default::default()
    };
    let gate = service.get_lane_gate(from_agent(&bearer, own_scope.clone()));
    let inspect = service.lane_inspect(from_agent(&bearer, own_scope));
    let blockers = service.list_blockers(from_agent(&bearer, lane_blockers("lane_triage")));
    let node = denied("cross-mission node read denied");
    assert_eq!(refused(gate.await.expect_err("gate")), node);
    assert_eq!(refused(inspect.await.expect_err("inspect")), node);
    assert_eq!(refused(blockers.await.expect_err("blockers")), node);
    let range = service.list_milestone_range(from_agent(&bearer, milestone(ids::MILESTONE_01)));
    assert_eq!(
        refused(range.await.expect_err("range")),
        denied("milestone outside agent mission scope")
    );
    let outcomes = daemon.list_recovery_outcomes(&outsider, recovery_outcomes());
    assert_eq!(
        outcomes.await.expect_err("outcomes").code(),
        Code::PermissionDenied
    );
    let status = v1::GetUpdateStatusRequest::default;
    let update = daemon.read_update_status(&phone(), status()).await;
    assert_eq!(
        refused(update.expect_err("update status")),
        denied("owner-only read denied for paired device")
    );

    let bridge = Actor::bridge("no-such-token", "default");
    let unknown = (Code::Unauthenticated, "unknown bridge token".to_owned());
    let outcomes = daemon
        .list_recovery_outcomes(&bridge, recovery_outcomes())
        .await;
    assert_eq!(refused(outcomes.expect_err("outcomes")), unknown);
    let update = daemon.read_update_status(&bridge, status()).await;
    assert_eq!(refused(update.expect_err("update status")), unknown);
    let receipt = daemon.get_receipt(&bridge, receipt_query(&bridge)).await;
    assert_eq!(
        refused(receipt.expect_err("receipt")),
        denied("bridge credential is limited to local browser RPCs")
    );

    revoke_and_change(&daemon, 1).await;
    let revoked = denied("device revoked");
    let outcomes = daemon
        .list_recovery_outcomes(&phone(), recovery_outcomes())
        .await;
    assert_eq!(refused(outcomes.expect_err("outcomes")), revoked);
    let receipt = daemon.get_receipt(&phone(), receipt_query(&phone())).await;
    assert_eq!(refused(receipt.expect_err("receipt")), revoked);
    let update = daemon.read_update_status(&Actor::owner(), status()).await;
    assert_eq!(refused(update.expect_err("update status")), revoked);
    daemon.shutdown();
}
