use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use akort_proto::v1;
use serde_json::json;

use super::claims::{
    ClaimRig, RIG_SERVER_GENERATION, TOOL, ToolHttp, WAIT, effect_ledger_rows, ledger_outcomes,
    settled, tool_result_rows,
};
use crate::daemon::{Actor, AkortDaemon};
use crate::mcp::McpError;
use crate::mcp::pool::claim::{ClaimLease, ClaimOutcome, SettleVerdict, settle_call_outcome};
use crate::mcp::pool::config::ExternalPoolConfig;
use crate::mcp::pool::effects::settle_external_tool_effect;
use crate::mcp::pool::entry::InFlightGuard;
use crate::mcp::pool::registry::ExternalMcpPool;
use crate::mcp::pool::test_support::live_pool;
use crate::mcp_config::{ExternalMcpServerSpec, ExternalMcpTransport};

#[tokio::test]
async fn token_revoked_mid_rpc_writes_no_result_and_releases_the_claim() {
    let rig = ClaimRig::open("mcp-claim-revoked").await;
    let call = rig.call_parked_mid_rpc().await;
    assert!(
        crate::mcp::revoke_token(&rig.daemon, &rig.token_id)
            .await
            .expect("revoke")
    );

    let refused = rig
        .finish(call)
        .await
        .expect_err("revoked result is refused");
    assert_eq!(refused.code(), "PERMISSION_DENIED");
    assert_eq!(tool_result_rows(&rig.daemon).await, 0);
    assert_eq!(
        ledger_outcomes(&rig.daemon).await,
        settled("released:revoked")
    );
    rig.daemon.shutdown();
}

#[tokio::test]
async fn turn_changed_mid_rpc_refuses_the_result_write() {
    let rig = ClaimRig::open("mcp-claim-turn").await;
    let call = rig.call_parked_mid_rpc().await;
    let agent_id = crate::fixture::ids::AGENT_CLIENT;
    rig.daemon
        .host(move |tx| {
            tx.internal()
                .agents
                .get_mut(agent_id)
                .expect("agent meta")
                .turn_id = "turn-after-rpc".into();
            Ok(())
        })
        .await
        .expect("host")
        .expect("advance turn");

    let refused = rig
        .finish(call)
        .await
        .expect_err("stale-turn result is refused");
    assert_eq!(refused.code(), "STALE_TURN");
    assert_eq!(tool_result_rows(&rig.daemon).await, 0);
    assert_eq!(
        ledger_outcomes(&rig.daemon).await,
        settled("released:turn_changed")
    );
    rig.daemon.shutdown();
}

#[tokio::test]
async fn disable_committed_mid_rpc_refuses_the_settle() {
    let rig = ClaimRig::open("mcp-claim-disabled").await;
    let call = rig.call_parked_mid_rpc().await;
    rig.commit_server(false, RIG_SERVER_GENERATION + 1).await;

    let refused = rig
        .finish(call)
        .await
        .expect_err("disabled server result is refused");
    assert_eq!(refused.code(), "GATE_BLOCKED");
    assert_eq!(tool_result_rows(&rig.daemon).await, 0);
    assert_eq!(
        ledger_outcomes(&rig.daemon).await,
        settled("released:server_disabled")
    );
    rig.daemon.shutdown();
}

#[tokio::test]
async fn role_grant_revoked_at_the_same_generation_refuses_claim_and_settle() {
    let rig = ClaimRig::open("mcp-claim-grant").await;
    rig.seed(akort_daemon_mission::harness::session_store::HandleState::Warm)
        .await;
    rig.commit_lead_grant(&["other"]).await;
    let denied = rig
        .pool
        .call_tool(&rig.daemon, &rig.actor, TOOL, json!({}))
        .await
        .expect_err("an ungranted role cannot claim");
    assert_eq!(denied.code(), "PERMISSION_DENIED");
    assert_eq!(effect_ledger_rows(&rig.daemon).await, 0);
    assert_eq!(rig.fake.calls.load(Ordering::Acquire), 0);

    rig.commit_lead_grant(&["docs"]).await;
    let call = rig.call_parked_mid_rpc().await;
    rig.commit_lead_grant(&["other"]).await;
    let refused = rig
        .finish(call)
        .await
        .expect_err("an ungranted result is refused");
    assert_eq!(refused.code(), "PERMISSION_DENIED");
    assert_eq!(tool_result_rows(&rig.daemon).await, 0);
    assert_eq!(
        ledger_outcomes(&rig.daemon).await,
        settled("released:role_not_granted")
    );
    let generation = rig.daemon.read(|s| {
        s.get::<v1::McpServer>("docs")
            .and_then(|server| server.r#ref.as_ref())
            .map(|r| r.revision)
    });
    assert_eq!(generation, Some(RIG_SERVER_GENERATION));
    rig.daemon.shutdown();
}

#[tokio::test]
async fn previous_attempt_cannot_settle_after_a_continuation() {
    let rig = ClaimRig::open("mcp-claim-continuation").await;
    let call = rig.call_parked_mid_rpc().await;
    let agent_id = crate::fixture::ids::AGENT_CLIENT;
    rig.daemon
        .host(move |tx| {
            tx.internal()
                .agents
                .get_mut(agent_id)
                .expect("agent meta")
                .turn_generation += 1;
            Ok(())
        })
        .await
        .expect("host")
        .expect("continue the turn");

    let refused = rig
        .finish(call)
        .await
        .expect_err("a superseded attempt cannot settle");
    assert_eq!(refused.code(), "STALE_TURN");
    assert_eq!(tool_result_rows(&rig.daemon).await, 0);
    assert_eq!(
        ledger_outcomes(&rig.daemon).await,
        settled("released:attempt_superseded")
    );
    rig.daemon.shutdown();
}

#[tokio::test]
async fn revoked_call_with_a_large_result_commits_no_artifact() {
    let rig = ClaimRig::open("mcp-claim-revoked-spill").await;
    let spill_rows =
        |daemon: &AkortDaemon| daemon.read(|s| (s.tables.artifacts.len(), s.tables.chunks.len()));
    rig.fake.large.store(true, Ordering::Release);
    rig.seed(akort_daemon_mission::harness::session_store::HandleState::Warm)
        .await;
    let spilled = rig
        .pool
        .call_tool(&rig.daemon, &rig.actor, TOOL, json!({}))
        .await
        .expect("an admitted large result spills");
    assert!(spilled.spilled);
    let baseline = spill_rows(&rig.daemon);
    assert_eq!(baseline.0, 1, "the control call committed one artifact");

    let call = rig.call_parked_mid_rpc().await;
    assert!(
        crate::mcp::revoke_token(&rig.daemon, &rig.token_id)
            .await
            .expect("revoke")
    );
    let refused = rig
        .finish(call)
        .await
        .expect_err("revoked result is refused");
    assert_eq!(refused.code(), "PERMISSION_DENIED");
    assert_eq!(spill_rows(&rig.daemon), baseline);
    assert_eq!(tool_result_rows(&rig.daemon).await, 1);
    rig.daemon.shutdown();
}

#[tokio::test]
async fn drain_marks_every_entry_draining_before_a_stalled_termination() {
    let fake = Arc::new(ToolHttp::default());
    let pool = Arc::new(ExternalMcpPool::with_config(
        ExternalPoolConfig::new().with_http_client(fake.clone()),
    ));
    let mut entries = Vec::new();
    for workspace in ["ws-a", "ws-b"] {
        let spec = ExternalMcpServerSpec::new(
            "docs",
            ExternalMcpTransport::StreamableHttp {
                url: "http://127.0.0.1:1/docs".into(),
                headers: BTreeMap::new(),
            },
            "cred",
            workspace,
        );
        pool.register_server(spec.clone()).expect("register");
        pool.list_tools_for_scope(&Actor::owner(), "cred", workspace)
            .await
            .expect("worker starts");
        entries.push(pool.get_or_create_entry(&spec).expect("held entry"));
    }

    fake.stall_delete.store(true, Ordering::Release);
    let drain = tokio::spawn({
        let pool = pool.clone();
        async move { pool.drain_and_terminate("docs", 0).await }
    });
    tokio::time::timeout(WAIT, fake.entered.notified())
        .await
        .expect("first termination stalls");

    for entry in &entries {
        let refused = InFlightGuard::acquire(entry.clone())
            .err()
            .expect("a held entry cannot start a call while its drain stalls");
        assert_eq!(refused.code(), "GATE_BLOCKED");
    }
    assert_eq!(fake.calls.load(Ordering::Acquire), 0);

    fake.release.notify_one();
    let drained = tokio::time::timeout(WAIT, drain)
        .await
        .expect("drain finishes")
        .expect("drain task");
    assert_eq!(drained, 2);
}

#[tokio::test]
async fn dropped_caller_mid_rpc_releases_the_claim_exactly_once() {
    let rig = ClaimRig::open("mcp-claim-dropped").await;
    let call = rig.call_parked_mid_rpc().await;
    call.abort();
    assert!(call.await.expect_err("aborted").is_cancelled());

    assert!(
        rig.pool
            .claim_settlers_idle(tokio::time::Instant::now() + WAIT)
            .await,
        "the dropped call's claim settler finishes"
    );
    assert_eq!(tool_result_rows(&rig.daemon).await, 0);
    assert_eq!(
        ledger_outcomes(&rig.daemon).await,
        settled("released:cancelled")
    );
    rig.daemon.shutdown();
}

#[tokio::test]
async fn a_permission_change_after_discovery_blocks_the_claim() {
    let rig = ClaimRig::open("mcp-claim-approval").await;
    rig.seed(akort_daemon_mission::harness::session_store::HandleState::Warm)
        .await;
    rig.daemon
        .host(|tx| {
            tx.internal()
                .agents
                .get_mut(crate::fixture::ids::AGENT_CLIENT)
                .expect("agent meta")
                .runtime_mode = Some(crate::state::ScopedMode {
                mode: v1::RuntimeMode::ApprovalRequired as i32,
                scope: v1::PermissionScope::Agent as i32,
            });
            Ok(())
        })
        .await
        .expect("host")
        .expect("tighten the mode");
    let blocked = ClaimLease::claim(
        &rig.daemon,
        &rig.pool.claim_settlers,
        &rig.actor,
        &rig.spec(),
        TOOL,
        "call-approval",
        None,
    )
    .await;
    assert!(
        matches!(&blocked, Err(err) if err.code() == "GATE_BLOCKED"),
        "claim must refuse inside its own transaction"
    );
    rig.daemon.shutdown();
}

#[tokio::test]
async fn spill_failure_settles_the_claim_failed_and_a_second_settle_is_a_no_op() {
    let rig = ClaimRig::open("mcp-claim-spill").await;
    rig.seed(akort_daemon_mission::harness::session_store::HandleState::Warm)
        .await;
    let lease = ClaimLease::claim(
        &rig.daemon,
        &rig.pool.claim_settlers,
        &rig.actor,
        &rig.spec(),
        TOOL,
        "call-spill",
        None,
    )
    .await
    .expect("claim")
    .expect("agents take a lease");
    let claim = lease.claim.clone().expect("unsettled claim");

    let spill = Err(McpError::Internal("artifact store unavailable".into()));
    let failed = settle_call_outcome(&rig.daemon, Some(lease), false, spill)
        .await
        .expect_err("spill failure propagates");
    assert_eq!(failed.code(), "INTERNAL");
    let after_first = settled("err:spill_failed:INTERNAL");
    assert_eq!(ledger_outcomes(&rig.daemon).await, after_first);
    assert_eq!(tool_result_rows(&rig.daemon).await, 1);

    let again = settle_external_tool_effect(
        &rig.daemon,
        rig.actor.clone(),
        claim,
        TOOL.to_owned(),
        ClaimOutcome::Failed("err:late".into()),
    )
    .await
    .expect("second settle");
    assert_eq!(again, SettleVerdict::AlreadySettled);
    assert_eq!(ledger_outcomes(&rig.daemon).await, after_first);
    assert_eq!(tool_result_rows(&rig.daemon).await, 1);
    rig.daemon.shutdown();
}

#[tokio::test]
async fn drained_generation_cannot_reinsert_a_worker_and_stale_specs_are_rejected() {
    let (pool, fake) = live_pool();
    let spec = |generation| {
        ExternalMcpServerSpec::new(
            "alpha",
            ExternalMcpTransport::StreamableHttp {
                url: "http://127.0.0.1:1/alpha".into(),
                headers: BTreeMap::new(),
            },
            "cred",
            "ws",
        )
        .with_generation(generation)
    };
    let held = spec(1);
    pool.register_server(held.clone()).expect("register gen 1");
    pool.list_tools_for_scope(&Actor::owner(), "cred", "ws")
        .await
        .expect("gen 1 worker starts");

    assert_eq!(pool.drain_and_terminate("alpha", 2).await, 1);
    assert_eq!(fake.terminations.load(Ordering::Acquire), 1);
    for stale in [held, spec(2)] {
        let blocked = pool
            .get_or_create_entry(&stale)
            .err()
            .expect("a drained generation cannot spawn a worker");
        assert_eq!(blocked.code(), "GATE_BLOCKED");
    }
    assert!(pool.active_pool_keys().is_empty());

    pool.register_server(spec(5)).expect("register gen 5");
    let older = pool
        .get_or_create_entry(&spec(4))
        .err()
        .expect("an older-than-committed spec is rejected");
    assert_eq!(older.code(), "REVISION_CONFLICT");
    assert!(pool.active_pool_keys().is_empty());
    pool.get_or_create_entry(&spec(5))
        .expect("committed gen admits");
    assert_eq!(pool.active_pool_keys().len(), 1);
}
