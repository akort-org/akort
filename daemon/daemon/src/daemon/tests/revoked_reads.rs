use std::sync::mpsc;
use std::time::Duration;

use akort_proto::v1::mission_service_server::MissionService;
use akort_proto::v1::plan_service_server::PlanService;
use tokio::sync::oneshot;
use tonic::{Code, Request};

use super::*;
use crate::daemon::test_support::revoked_reads::*;
use crate::server::{AkortService, CREDENTIAL_HEADER};

const DEADLINE: Duration = Duration::from_secs(60);

fn from_agent<T>(bearer: &str, message: T) -> Request<T> {
    let mut request = Request::new(message);
    request
        .metadata_mut()
        .insert(CREDENTIAL_HEADER, bearer.parse().expect("header"));
    request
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
