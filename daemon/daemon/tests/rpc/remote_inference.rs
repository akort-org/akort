use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::common;
use akort_daemon_harness::routing::endpoints::reconcile_route_endpoints;
use akort_daemon_kernel::Io;
use akort_daemon_kernel::state::AccountEndpoint;
use akort_daemon_mission::remote::{ToolCall, ToolExecutor, ToolOutcome};
use akort_daemon_mission::scheduler::ranked_accounts;
use akort_daemon_routing::routing::accounts::{SourceBinding, register_source};
use akort_daemon_runtime::bound::remote::LoopbackPeer;
use akort_daemon_runtime::daemon::AkortDaemon;
use akort_daemon_runtime::fixture::ids;
use akort_proto::v1;
use common::*;

mod admission;
mod reservation;

/// A seeded origin started with a flag for its Local /v1 account, which has no endpoint of its own.
async fn open_origin(
    dir: &TestDir,
    clock: Arc<akort_daemon_kernel::clock::ManualClock>,
) -> Arc<AkortDaemon> {
    let daemon = open_seeded(dir, clock);
    let endpoint = AccountEndpoint {
        url: "https://studio-flag.example/v1".into(),
        secret: None,
    };
    let flags = BTreeMap::from([(ids::ACCOUNT_STUDIO_GPU.to_owned(), endpoint)]);
    let routed = reconcile_route_endpoints(&daemon, &flags).await;
    assert_eq!(routed.expect("route the studio account"), 1);
    daemon
}

#[derive(Default)]
struct CountingExecutor(AtomicUsize);

impl ToolExecutor for CountingExecutor {
    fn execute(&self, call: ToolCall) -> Io<'_, Result<String, String>> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move { Ok(format!("{} applied", call.tool_key)) })
    }
}

async fn spawn_researcher(daemon: &AkortDaemon) -> String {
    let receipt = daemon
        .submit(
            &owner(),
            v1::SpawnRequest {
                meta: meta(mission(ids::MISSION_LIVE), 0),
                parent_id: ids::AGENT_COORDINATOR.into(),
                role_key: ids::ROLE_PROBE.into(),
                stages_ref: Some(v1::Ref {
                    kind: "stages".into(),
                    id: "guided".into(),
                    ..Default::default()
                }),
                route_ref: None,
                wave_id: None,
                expected_wave_generation: None,
                stages: Vec::new(),
                ..Default::default()
            },
        )
        .await
        .expect("spawn");
    assert_accepted(&receipt);
    receipt.result.expect("agent ref").id
}

#[tokio::test]
async fn remote_inference_fallback_keeps_execution_and_ledger_on_origin() {
    let local_dir = TestDir::new("origin");
    let studio_dir = TestDir::new("studio");
    let clock = clock();
    let local = open_origin(&local_dir, clock.clone()).await;
    install_probe_policy(&local).await;
    let studio = open_plain(&studio_dir, ids::ENV_STUDIO, clock.clone());
    let linked = studio
        .submit(
            &owner(),
            v1::LinkEnvironmentRequest {
                meta: meta(target(ids::ENV_STUDIO), 0),
                route_ref: Some(v1::Ref {
                    kind: "tailscale".into(),
                    id: "local.tailnet.ts.net".into(),
                    revision: 0,
                    environment_id: ids::ENV_LOCAL.into(),
                }),
            },
        )
        .await
        .expect("link origin");
    assert_accepted(&linked);

    let agent_id = spawn_researcher(&local).await;
    let pin = local
        .read(|s| s.get::<v1::Pin>(&agent_id).cloned())
        .expect("pin");
    assert_eq!(
        (pin.generation, pin.account_key.as_str()),
        (1, ids::ACCOUNT_CLAUDE_MAX)
    );
    assert_eq!(
        pin.route.as_ref().map(|r| r.harness_key.as_str()),
        Some("claude")
    );

    // Studio commits the slot but its acknowledgment is lost; the origin retries the same key.
    let peer = LoopbackPeer::new(studio.clone());
    peer.drop_next_acks(1);
    let remote_pin = local
        .fallback_to_remote_inference(&agent_id, 3, Some(v1::ErrorClass::ProviderOutage), &peer)
        .await
        .expect("remote fallback");
    assert_eq!(remote_pin.generation, 2);
    let route = remote_pin.route.clone().expect("route");
    assert_eq!(route.environment_id, ids::ENV_STUDIO);
    assert_eq!(
        route.execution_mode,
        Some(v1::RouteExecutionMode::RemoteInferenceLocalExecution as i32)
    );
    let lease_id = remote_pin
        .inference_slot_lease_id
        .clone()
        .expect("slot lease");
    assert_eq!(
        count(&studio, "SELECT COUNT(*) FROM inference_slot_leases"),
        1,
        "one lease despite the lost ack"
    );
    assert_eq!(
        count(&local, "SELECT COUNT(*) FROM inference_slot_leases"),
        0
    );
    assert_eq!(
        count(
            &local,
            "SELECT COUNT(*) FROM outbox WHERE kind = 'inference_slot_reserve' AND state = 'done'"
        ),
        1
    );

    // The inference host proposes the same tool call twice; the origin executes it once.
    let executor = CountingExecutor::default();
    let turn_id = local
        .read(|s| s.internal.agents.get(&agent_id).map(|m| m.turn_id.clone()))
        .expect("turn");
    let call = ToolCall {
        agent_id: agent_id.clone(),
        turn_id,
        call_id: "call-apply-eta".into(),
        tool_key: "edit_file".into(),
        arguments: "{\"path\":\"src/delivery/eta.rs\"}".into(),
        owner_epoch: 1,
    };
    let first = local
        .apply_tool_proposal(call.clone(), &executor)
        .await
        .expect("first proposal");
    assert!(matches!(first, ToolOutcome::Executed(_)));
    let redelivered = local
        .apply_tool_proposal(call.clone(), &executor)
        .await
        .expect("redelivered");
    assert!(matches!(redelivered, ToolOutcome::Reused(_)));
    assert_eq!(
        executor.0.load(Ordering::SeqCst),
        1,
        "exactly one tool execution"
    );
    assert_eq!(
        count(
            &local,
            "SELECT COUNT(*) FROM tool_results WHERE executed_on = 'env-local'"
        ),
        1
    );
    assert_eq!(count(&studio, "SELECT COUNT(*) FROM tool_results"), 0);
    assert_eq!(
        count(&studio, "SELECT COUNT(*) FROM effect_ledger"),
        0,
        "Studio never writes the effect ledger"
    );

    // Authority never moved: execution host, owner epoch and handoff fence are unchanged.
    let execution_env = local.read(|s| {
        s.get::<v1::Agent>(&agent_id)
            .map(|a| a.execution_environment_id.clone())
    });
    assert_eq!(execution_env.as_deref(), Some(ids::ENV_LOCAL));
    let owner_epoch =
        local.read(|s| akort_daemon_mission::remote::mission_owner_epoch(s, ids::MISSION_LIVE));
    assert_eq!(owner_epoch, Some((1, ids::ENV_LOCAL.to_owned())));
    assert!(local.read(|s| s.tables.handoffs.is_empty()));
    assert!(studio.read(|s| s.tables.handoffs.is_empty()));

    // Failback with a lost release acknowledgment releases the one lease idempotently.
    end_turn(&local, &agent_id)
        .await
        .expect("turn boundary before failback");
    peer.drop_next_acks(1);
    let back = local
        .failback_from_remote(&agent_id, &peer)
        .await
        .expect("failback");
    assert_eq!(back.generation, 3);
    assert_eq!(
        back.route.as_ref().map(|r| r.harness_key.as_str()),
        Some("claude")
    );
    assert!(back.inference_slot_lease_id.is_none());
    assert_eq!(
        count(
            &studio,
            &format!(
                "SELECT COUNT(*) FROM inference_slot_leases WHERE lease_id = '{lease_id}' AND state = 'released'"
            )
        ),
        1
    );
    assert_eq!(
        count(&studio, "SELECT COUNT(*) FROM inference_slot_leases"),
        1
    );
    let after = local
        .apply_tool_proposal(call, &executor)
        .await
        .expect("after failback");
    assert!(matches!(after, ToolOutcome::Reused(_)));
    assert_eq!(executor.0.load(Ordering::SeqCst), 1);
    let route_kinds: Vec<i32> = local.read(|s| {
        let mut events: Vec<&v1::RouteEvent> = s
            .tables
            .route_events
            .values()
            .filter(|e| e.agent_id == agent_id)
            .collect();
        events.sort_by_key(|e| e.pin_generation);
        events.iter().filter_map(|e| e.kind).collect()
    });
    assert_eq!(
        route_kinds,
        [
            v1::RouteEventKind::Pinned as i32,
            v1::RouteEventKind::Rollover as i32,
            v1::RouteEventKind::Failback as i32
        ]
    );
}

#[tokio::test]
async fn route_execution_mode_must_match_the_hosts() {
    let dir = TestDir::new("modes");
    let daemon = open_seeded(&dir, clock());
    install_probe_policy(&daemon).await;
    let mismatched = v1::FallbackEntry {
        r#ref: None,
        ordinal: 1,
        route: Some(v1::RouteTarget {
            environment_id: ids::ENV_STUDIO.into(),
            harness_key: ids::HARNESS_LOCAL_V1.into(),
            model_key: ids::MODEL_QWEN.into(),
            pool_key: ids::POOL_STUDIO_GPU.into(),
            effort_key: None,
            execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
        }),
        trigger_override: None,
    };
    assert!(
        daemon
            .set_fallback_chain(POLICY_PROBE, vec![mismatched.clone()])
            .await
            .is_err()
    );
    let mut missing_mode = mismatched;
    missing_mode.route.as_mut().expect("route").execution_mode = None;
    assert!(
        daemon
            .set_fallback_chain(POLICY_PROBE, vec![missing_mode])
            .await
            .is_err()
    );
    let chain = daemon.read(|s| {
        s.tables
            .fallback_entries
            .keys()
            .filter(|key| key.starts_with("chain-policy-probe/"))
            .count()
    });
    assert_eq!(chain, 3, "rejected chains leave the committed chain intact");
}

async fn linked_studio(
    dir: &TestDir,
    clock: std::sync::Arc<akort_daemon_kernel::clock::ManualClock>,
) -> std::sync::Arc<AkortDaemon> {
    linked_peer(dir, ids::ENV_STUDIO, clock).await
}

/// A host that knows the origin, so it grants the origin whatever slot it asks for.
async fn linked_peer(
    dir: &TestDir,
    env: &str,
    clock: Arc<akort_daemon_kernel::clock::ManualClock>,
) -> Arc<AkortDaemon> {
    let peer = open_plain(dir, env, clock);
    let linked = peer
        .submit(
            &owner(),
            v1::LinkEnvironmentRequest {
                meta: meta(target(env), 0),
                route_ref: Some(v1::Ref {
                    kind: "tailscale".into(),
                    id: "local.tailnet.ts.net".into(),
                    revision: 0,
                    environment_id: ids::ENV_LOCAL.into(),
                }),
            },
        )
        .await
        .expect("link origin");
    assert_accepted(&linked);
    peer
}

fn owner_epoch(daemon: &AkortDaemon) -> Option<(u64, String)> {
    daemon.read(|s| akort_daemon_mission::remote::mission_owner_epoch(s, ids::MISSION_LIVE))
}

#[tokio::test]
async fn fenced_handoff_requires_prepare_transfer_and_rejects_stale_epoch_tool_claims() {
    let dir = TestDir::new("handoff-fence");
    let studio_dir = TestDir::new("handoff-studio");
    let clock = clock();
    let daemon = open_seeded(&dir, clock.clone());
    let studio = linked_studio(&studio_dir, clock).await;
    let peer = LoopbackPeer::new(studio.clone());
    let executor = CountingExecutor::default();
    let to_studio = || v1::Target {
        entity_id: Some(ids::ENV_STUDIO.into()),
        ..mission(ids::MISSION_LIVE)
    };

    let mission_rev = daemon.read(|s| {
        s.get::<v1::Mission>(ids::MISSION_LIVE)
            .and_then(|m| m.r#ref.as_ref().map(|r| r.revision))
            .expect("mission")
    });
    assert!(
        daemon
            .read(|s| akort_daemon_mission::remote::mission_checkpoint(s, ids::MISSION_LIVE))
            .is_none(),
        "a running mission has no checkpoint"
    );
    let paused = daemon
        .submit(
            &owner(),
            v1::PauseTreeRequest {
                meta: meta(mission(ids::MISSION_LIVE), mission_rev),
            },
        )
        .await
        .expect("pause");
    assert_accepted(&paused);
    let checkpoint = daemon
        .read(|s| akort_daemon_mission::remote::mission_checkpoint(s, ids::MISSION_LIVE))
        .expect("pause records a checkpoint");

    // (a) A non-empty but unrecorded checkpoint is rejected by both steps.
    let arbitrary = v1::Ref {
        kind: "checkpoints".into(),
        id: "ckpt-live-001".into(),
        revision: 1,
        environment_id: ids::ENV_LOCAL.into(),
    };
    let forged_prepare = daemon
        .submit(
            &owner(),
            v1::PrepareTransferRequest {
                meta: meta(to_studio(), 1),
                transfer_ref: Some(arbitrary.clone()),
            },
        )
        .await
        .expect("forged prepare");
    assert_rejected(&forged_prepare, v1::IssueCode::InvalidArgument);
    let forged_handoff = daemon
        .submit(
            &owner(),
            v1::HandoffMissionRequest {
                meta: meta(mission(ids::MISSION_LIVE), 0),
                destination_id: ids::ENV_STUDIO.into(),
                checkpoint_ref: Some(arbitrary),
                handoff_fence: 2,
            },
        )
        .await
        .expect("forged handoff");
    assert_rejected(&forged_handoff, v1::IssueCode::InvalidArgument);

    let unprepared = daemon
        .submit(
            &owner(),
            v1::HandoffMissionRequest {
                meta: meta(mission(ids::MISSION_LIVE), 0),
                destination_id: ids::ENV_STUDIO.into(),
                checkpoint_ref: Some(checkpoint.clone()),
                handoff_fence: 2,
            },
        )
        .await
        .expect("unprepared handoff");
    assert_rejected(&unprepared, v1::IssueCode::GateBlocked);

    let prepared = daemon
        .submit(
            &owner(),
            v1::PrepareTransferRequest {
                meta: meta(to_studio(), 1),
                transfer_ref: Some(checkpoint.clone()),
            },
        )
        .await
        .expect("prepare transfer");
    assert_accepted(&prepared);
    let handoff_id = prepared.result.expect("handoff ref").id;
    assert_eq!(
        daemon.read(|s| s.get::<v1::Handoff>(&handoff_id).and_then(|h| h.state)),
        Some(v1::HandoffState::Preparing as i32)
    );

    // (b) Without the destination's acknowledgment the source is not retired.
    let unacked = daemon
        .submit(
            &owner(),
            v1::HandoffMissionRequest {
                meta: meta(mission(ids::MISSION_LIVE), 0),
                destination_id: ids::ENV_STUDIO.into(),
                checkpoint_ref: Some(checkpoint.clone()),
                handoff_fence: 2,
            },
        )
        .await
        .expect("unacknowledged handoff");
    assert_rejected(&unacked, v1::IssueCode::GateBlocked);
    assert_eq!(
        unacked
            .issue
            .as_ref()
            .and_then(|i| i.blockers.as_ref())
            .map(|b| (b.kind.as_str(), b.id.as_str())),
        Some((
            akort_daemon_mission::remote::TRANSFER_ACK_KIND,
            handoff_id.as_str()
        ))
    );
    assert_eq!(owner_epoch(&daemon), Some((1, ids::ENV_LOCAL.to_owned())));

    let bad_epoch_claim = daemon
        .apply_tool_proposal(
            ToolCall {
                agent_id: ids::AGENT_EVENTS.into(),
                turn_id: "turn-events-01".into(),
                call_id: "call-bad-epoch".into(),
                tool_key: "edit_file".into(),
                arguments: "{}".into(),
                owner_epoch: 99,
            },
            &executor,
        )
        .await
        .expect_err("mismatched epoch claim rejected");
    assert_eq!(bad_epoch_claim.code(), tonic::Code::FailedPrecondition);
    assert!(
        bad_epoch_claim
            .message()
            .contains("ISSUE_CODE_REVISION_CONFLICT")
    );
    assert_eq!(executor.0.load(Ordering::SeqCst), 0);

    // The destination accepts over the authenticated peer transport, surviving a lost ack.
    peer.drop_next_acks(1);
    daemon
        .confirm_transfer(&handoff_id, &peer)
        .await
        .expect("destination acknowledges");
    assert_eq!(
        count(
            &studio,
            &format!(
                "SELECT COUNT(*) FROM entities WHERE kind = 'host_receipts' AND id = 'env-local:transfer:{handoff_id}'"
            )
        ),
        1
    );

    // (c) Verified checkpoint plus acknowledgment advances the epoch.
    let handed = daemon
        .submit(
            &owner(),
            v1::HandoffMissionRequest {
                meta: meta(mission(ids::MISSION_LIVE), 0),
                destination_id: ids::ENV_STUDIO.into(),
                checkpoint_ref: Some(checkpoint),
                handoff_fence: 2,
            },
        )
        .await
        .expect("handoff");
    assert_accepted(&handed);
    assert_eq!(handed.revision, 2);
    assert_eq!(
        handed.result.as_ref().map(|r| (r.id.as_str(), r.revision)),
        Some((handoff_id.as_str(), 2))
    );
    assert_eq!(owner_epoch(&daemon), Some((2, ids::ENV_STUDIO.to_owned())));
    assert_eq!(
        daemon.read(|s| s.get::<v1::Handoff>(&handoff_id).and_then(|h| h.state)),
        Some(v1::HandoffState::Fenced as i32)
    );

    let stale_claim = daemon
        .apply_tool_proposal(
            ToolCall {
                agent_id: ids::AGENT_EVENTS.into(),
                turn_id: "turn-events-01".into(),
                call_id: "call-stale-epoch".into(),
                tool_key: "edit_file".into(),
                arguments: "{}".into(),
                owner_epoch: 1,
            },
            &executor,
        )
        .await
        .expect_err("stale epoch rejected after handoff");
    assert_eq!(stale_claim.code(), tonic::Code::FailedPrecondition);
    assert!(
        stale_claim
            .message()
            .contains("ISSUE_CODE_REVISION_CONFLICT")
    );
    assert_eq!(executor.0.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn superseded_reservation_keeps_blocking_its_original_account_until_released() {
    let local_dir = TestDir::new("res-origin");
    let studio_dir = TestDir::new("res-studio");
    let clock = clock();
    let local = open_origin(&local_dir, clock.clone()).await;
    install_probe_policy(&local).await;
    let studio = linked_studio(&studio_dir, clock).await;
    let agent_id = spawn_researcher(&local).await;

    // Every acknowledgment is lost: the reservation stays unresolved on the remote account.
    let peer = LoopbackPeer::new(studio.clone());
    peer.drop_next_acks(3);
    let held = local
        .fallback_to_remote_inference(&agent_id, 3, Some(v1::ErrorClass::ProviderOutage), &peer)
        .await
        .expect_err("reservation held for reconciliation");
    assert_eq!(held.code(), tonic::Code::Unavailable);
    let remote_pin = local
        .read(|s| s.get::<v1::Pin>(&agent_id).cloned())
        .expect("remote pin");
    let account = remote_pin.account_key.clone();
    let harness = remote_pin
        .route
        .as_ref()
        .expect("route")
        .harness_key
        .clone();

    // Removing the pin must not drop the reservation from its original account's detachment gate.
    let stopped = local
        .submit(
            &owner(),
            v1::StopAgentRequest {
                meta: meta(entity(&agent_id), 0),
                turn_id: String::new(),
            },
        )
        .await
        .expect("stop");
    assert_accepted(&stopped);
    assert!(local.read(|s| s.get::<v1::Pin>(&agent_id).is_none()));
    let status = || {
        local.read(|s| {
            s.get::<v1::Account>(&account)
                .map(|a| (a.status, a.pending_status))
                .expect("account")
        })
    };
    let keep = local
        .submit(
            &owner(),
            v1::SetAccountStatusRequest {
                harness_id: harness,
                account_id: account.clone(),
                status: Some(v1::AccountLifecycleStatus::AccountStatusDisconnected as i32),
                drain_policy: Some(v1::AccountDrainPolicy::AccountDrainKeepPins as i32),
                idempotency_key: rid(),
            },
        )
        .await
        .expect("keep pins disconnect");
    assert_accepted(&keep);
    assert_eq!(
        status(),
        (
            Some(v1::AccountLifecycleStatus::AccountStatusDraining as i32),
            Some(v1::AccountLifecycleStatus::AccountStatusDisconnected as i32),
        ),
        "the unresolved reservation still holds its original account"
    );

    local
        .release_inference_reservation(&agent_id, remote_pin.generation, &peer)
        .await
        .expect("release superseded reservation");
    assert_eq!(
        status(),
        (
            Some(v1::AccountLifecycleStatus::AccountStatusDisconnected as i32),
            None
        )
    );
    assert_eq!(
        count(
            &studio,
            "SELECT COUNT(*) FROM inference_slot_leases WHERE state = 'released'"
        ),
        1
    );
    assert!(local.read(|s| s.internal.inference_reservations.is_empty()));
}

async fn turn_source(daemon: &AkortDaemon, account_id: &'static str, enabled: bool) {
    let turned = daemon.host(move |tx| {
        tx.sql
            .execute(
                "UPDATE account_sources SET enabled = ?2 WHERE account_id = ?1",
                rusqlite::params![account_id, enabled],
            )
            .map_err(|_| akort_daemon_kernel::error::issue(v1::IssueCode::Unsupported))
    });
    assert_eq!(turned.await.expect("host").expect("turn the source"), 1);
}

#[tokio::test]
async fn the_remote_fallback_skips_accounts_whose_source_is_missing_or_off() {
    const BARE: &str = "a-bare";
    const OFF: &str = "b-off";
    let local_dir = TestDir::new("sourceless-origin");
    let studio_dir = TestDir::new("sourceless-studio");
    let clock = clock();
    let local = open_origin(&local_dir, clock.clone()).await;
    install_probe_policy(&local).await;
    let studio = linked_studio(&studio_dir, clock).await;
    let agent_id = spawn_researcher(&local).await;
    local
        .host(|tx| {
            let seeded = tx.get::<v1::Account>(ids::ACCOUNT_STUDIO_GPU).cloned();
            let seeded = seeded.expect("studio account");
            let meta = tx.internal_ref().accounts[ids::ACCOUNT_STUDIO_GPU].clone();
            for id in [BARE, OFF] {
                let mut account = seeded.clone();
                account.r#ref = Some(tx.make_ref("accounts", id, 1));
                tx.put(account);
                tx.internal().accounts.insert(id.into(), meta.clone());
            }
            let endpoint = SourceBinding::Endpoint("https://off.example/v1");
            register_source(tx, "local_v1", OFF, "Off", 0, endpoint).expect("register");
            Ok(())
        })
        .await
        .expect("host")
        .expect("add the accounts");
    turn_source(&local, OFF, false).await;
    turn_source(&local, ids::ACCOUNT_STUDIO_GPU, false).await;
    let now_ms = chrono::DateTime::<chrono::Utc>::MAX_UTC.timestamp_millis();
    let ranked =
        local.read(|s| ranked_accounts(s, &Default::default(), ids::POOL_STUDIO_GPU, now_ms));
    assert_eq!(ranked, [BARE, OFF, ids::ACCOUNT_STUDIO_GPU]);

    let peer = LoopbackPeer::new(studio.clone());
    let cause = Some(v1::ErrorClass::ProviderOutage);
    let refused = local
        .fallback_to_remote_inference(&agent_id, 3, cause, &peer)
        .await
        .expect_err("no account of the pool has a source that is on");
    assert_eq!(refused.code(), tonic::Code::FailedPrecondition);
    assert!(refused.message().contains("ISSUE_CODE_GATE_BLOCKED"));
    let pin = local.read(|s| s.get::<v1::Pin>(&agent_id).cloned());
    let pin = pin.expect("pin");
    assert_eq!(
        (pin.generation, pin.account_key.as_str()),
        (1, ids::ACCOUNT_CLAUDE_MAX)
    );
    let reservations = "SELECT COUNT(*) FROM outbox WHERE kind = 'inference_slot_reserve'";
    assert_eq!(count(&local, reservations), 0);

    turn_source(&local, ids::ACCOUNT_STUDIO_GPU, true).await;
    let remote = local
        .fallback_to_remote_inference(&agent_id, 3, cause, &peer)
        .await
        .expect("remote fallback");
    assert_eq!(remote.account_key, ids::ACCOUNT_STUDIO_GPU);
}

fn mission_revision(daemon: &AkortDaemon) -> u64 {
    daemon.read(|s| {
        s.get::<v1::Mission>(ids::MISSION_LIVE)
            .and_then(|m| m.r#ref.as_ref().map(|r| r.revision))
            .expect("mission")
    })
}

async fn set_paused(daemon: &AkortDaemon, paused: bool) -> Option<v1::Ref> {
    let meta = meta(mission(ids::MISSION_LIVE), mission_revision(daemon));
    let receipt = if paused {
        daemon.submit(&owner(), v1::PauseTreeRequest { meta }).await
    } else {
        daemon
            .submit(&owner(), v1::ResumeTreeRequest { meta })
            .await
    }
    .expect("pause or resume");
    assert_accepted(&receipt);
    daemon.read(|s| akort_daemon_mission::remote::mission_checkpoint(s, ids::MISSION_LIVE))
}

#[tokio::test]
async fn transfer_acknowledgment_binds_one_preparation_and_checkpoint() {
    let dir = TestDir::new("handoff-reprepare");
    let studio_dir = TestDir::new("handoff-reprepare-studio");
    let clock = clock();
    let daemon = open_seeded(&dir, clock.clone());
    let studio = linked_studio(&studio_dir, clock).await;
    let peer = LoopbackPeer::new(studio.clone());
    let prepare = |checkpoint: v1::Ref| v1::PrepareTransferRequest {
        meta: meta(
            v1::Target {
                entity_id: Some(ids::ENV_STUDIO.into()),
                ..mission(ids::MISSION_LIVE)
            },
            1,
        ),
        transfer_ref: Some(checkpoint),
    };
    let handoff = |checkpoint: v1::Ref| v1::HandoffMissionRequest {
        meta: meta(mission(ids::MISSION_LIVE), 0),
        destination_id: ids::ENV_STUDIO.into(),
        checkpoint_ref: Some(checkpoint),
        handoff_fence: 2,
    };

    let first_checkpoint = set_paused(&daemon, true).await.expect("checkpoint 1");
    let first = daemon
        .submit(&owner(), prepare(first_checkpoint.clone()))
        .await
        .expect("prepare 1");
    assert_accepted(&first);
    let first_ref = first.result.expect("handoff ref");
    assert_eq!(first.revision, 1);
    assert_eq!(first_ref.revision, 1);
    let handoff_id = first_ref.id;
    let first_preparation = daemon
        .confirm_transfer(&handoff_id, &peer)
        .await
        .expect("confirm 1");

    assert!(set_paused(&daemon, false).await.is_none());
    let second_checkpoint = set_paused(&daemon, true).await.expect("checkpoint 2");
    assert_ne!(second_checkpoint.id, first_checkpoint.id);
    let second = daemon
        .submit(&owner(), prepare(second_checkpoint.clone()))
        .await
        .expect("prepare 2");
    assert_accepted(&second);
    let second_ref = second.result.expect("handoff ref");
    assert_eq!(second_ref.id, handoff_id);
    assert_eq!(second.revision, 2);
    assert_eq!(second_ref.revision, 2);
    assert!(second_ref.revision > first_preparation.r#ref.as_ref().expect("ref").revision);

    // The first preparation's acknowledgment cannot retire the source for the second one.
    let unconfirmed = daemon
        .submit(&owner(), handoff(second_checkpoint.clone()))
        .await
        .expect("handoff without confirming prepare 2");
    assert_rejected(&unconfirmed, v1::IssueCode::GateBlocked);
    assert_eq!(
        unconfirmed
            .issue
            .as_ref()
            .and_then(|i| i.blockers.as_ref())
            .map(|b| b.kind.as_str()),
        Some(akort_daemon_mission::remote::TRANSFER_ACK_KIND)
    );
    assert_eq!(owner_epoch(&daemon), Some((1, ids::ENV_LOCAL.to_owned())));
    let superseded = daemon
        .submit(&owner(), handoff(first_checkpoint))
        .await
        .expect("handoff on the superseded checkpoint");
    assert_rejected(&superseded, v1::IssueCode::InvalidArgument);
    assert_eq!(owner_epoch(&daemon), Some((1, ids::ENV_LOCAL.to_owned())));

    // Confirming the second preparation records a fresh destination receipt bound to its checkpoint.
    daemon
        .confirm_transfer(&handoff_id, &peer)
        .await
        .expect("confirm 2");
    let receipt_id = format!("{}:transfer:{handoff_id}", ids::ENV_LOCAL);
    let bound = studio
        .read(|s| s.get::<v1::HostReceipt>(&receipt_id).cloned())
        .and_then(|r| r.receipt)
        .expect("destination receipt");
    assert_eq!(bound.revision, second_ref.revision);
    assert_eq!(
        bound.result.as_ref().map(|r| r.id.as_str()),
        Some(second_checkpoint.id.as_str())
    );

    // The destination refuses a replayed earlier preparation or a different checkpoint for this one.
    let replayed = studio
        .accept_inbound_transfer(first_preparation)
        .await
        .expect_err("earlier preparation replayed at destination");
    assert!(replayed.message().contains("ISSUE_CODE_REVISION_CONFLICT"));
    let mut forged = daemon
        .read(|s| s.get::<v1::Handoff>(&handoff_id).cloned())
        .expect("handoff");
    forged.checkpoint_ref = Some(v1::Ref {
        id: "ckpt-forged".into(),
        ..second_checkpoint.clone()
    });
    let forged = studio
        .accept_inbound_transfer(forged)
        .await
        .expect_err("same preparation with a different checkpoint");
    assert!(forged.message().contains("ISSUE_CODE_REVISION_CONFLICT"));

    let handed = daemon
        .submit(&owner(), handoff(second_checkpoint))
        .await
        .expect("handoff after confirming prepare 2");
    assert_accepted(&handed);
    assert_eq!(handed.revision, 3);
    assert_eq!(
        handed.result.as_ref().map(|r| (r.id.as_str(), r.revision)),
        Some((handoff_id.as_str(), 3))
    );
    assert_eq!(owner_epoch(&daemon), Some((2, ids::ENV_STUDIO.to_owned())));
}

#[tokio::test]
async fn confirm_transfer_rejects_mismatched_destination_transfer_receipt() {
    use akort_daemon_kernel::Io;
    use akort_daemon_mission::remote::{
        PeerError, RemotePeer, SlotLease, SlotReservation, TransferReceipt,
    };

    struct FakeReceiptPeer {
        env: String,
        receipt: TransferReceipt,
    }

    impl RemotePeer for FakeReceiptPeer {
        fn environment_id(&self) -> &str {
            &self.env
        }

        fn reserve_inference_slot(
            &self,
            _reservation: SlotReservation,
        ) -> Io<'_, Result<SlotLease, PeerError>> {
            Box::pin(async { Err(PeerError::Rejected("unused".into())) })
        }

        fn release_inference_slot(
            &self,
            _origin_environment_id: String,
            _lease_id: String,
        ) -> Io<'_, Result<(), PeerError>> {
            Box::pin(async { Err(PeerError::Rejected("unused".into())) })
        }

        fn accept_transfer(
            &self,
            _handoff: v1::Handoff,
        ) -> Io<'_, Result<TransferReceipt, PeerError>> {
            let receipt = self.receipt.clone();
            Box::pin(async move { Ok(receipt) })
        }
    }

    let dir = TestDir::new("handoff-mismatched-receipt");
    let clock = clock();
    let daemon = open_seeded(&dir, clock);
    let checkpoint = set_paused(&daemon, true).await.expect("checkpoint");
    let prepared = daemon
        .submit(
            &owner(),
            v1::PrepareTransferRequest {
                meta: meta(
                    v1::Target {
                        entity_id: Some(ids::ENV_STUDIO.into()),
                        ..mission(ids::MISSION_LIVE)
                    },
                    1,
                ),
                transfer_ref: Some(checkpoint.clone()),
            },
        )
        .await
        .expect("prepare transfer");
    assert_accepted(&prepared);
    let prepared_ref = prepared.result.expect("handoff ref");
    let handoff_id = prepared_ref.id.clone();

    let canonical = TransferReceipt {
        transfer_id: handoff_id.clone(),
        destination_environment_id: ids::ENV_STUDIO.into(),
        preparation_revision: prepared_ref.revision,
        checkpoint_ref: checkpoint.clone(),
        next_epoch: 2,
    };

    let mismatched_cases = [
        (
            "wrong transfer_id",
            TransferReceipt {
                transfer_id: "handoff-other-2".into(),
                ..canonical.clone()
            },
        ),
        (
            "wrong destination_environment_id",
            TransferReceipt {
                destination_environment_id: ids::ENV_LAB.into(),
                ..canonical.clone()
            },
        ),
        (
            "wrong preparation_revision",
            TransferReceipt {
                preparation_revision: prepared_ref.revision + 1,
                ..canonical.clone()
            },
        ),
        (
            "wrong checkpoint_ref",
            TransferReceipt {
                checkpoint_ref: v1::Ref {
                    id: "ckpt-other".into(),
                    ..checkpoint.clone()
                },
                ..canonical.clone()
            },
        ),
        (
            "wrong next_epoch",
            TransferReceipt {
                next_epoch: 3,
                ..canonical.clone()
            },
        ),
    ];

    for (label, bad_receipt) in mismatched_cases {
        let peer = FakeReceiptPeer {
            env: ids::ENV_STUDIO.into(),
            receipt: bad_receipt,
        };
        let err = daemon
            .confirm_transfer(&handoff_id, &peer)
            .await
            .expect_err(label);
        assert_eq!(err.code(), tonic::Code::FailedPrecondition, "{label}");
        assert!(
            daemon.read(|s| s.internal.transfer_acknowledgments.is_empty()),
            "mismatched receipt ({label}) must not record an ack"
        );
        let refused = daemon
            .submit(
                &owner(),
                v1::HandoffMissionRequest {
                    meta: meta(mission(ids::MISSION_LIVE), 0),
                    destination_id: ids::ENV_STUDIO.into(),
                    checkpoint_ref: Some(checkpoint.clone()),
                    handoff_fence: 2,
                },
            )
            .await
            .expect("handoff refused");
        assert_rejected(&refused, v1::IssueCode::GateBlocked);
        assert_eq!(owner_epoch(&daemon), Some((1, ids::ENV_LOCAL.to_owned())));
    }

    let valid_peer = FakeReceiptPeer {
        env: ids::ENV_STUDIO.into(),
        receipt: canonical,
    };
    daemon
        .confirm_transfer(&handoff_id, &valid_peer)
        .await
        .expect("matching receipt accepted");
    let handed = daemon
        .submit(
            &owner(),
            v1::HandoffMissionRequest {
                meta: meta(mission(ids::MISSION_LIVE), 0),
                destination_id: ids::ENV_STUDIO.into(),
                checkpoint_ref: Some(checkpoint),
                handoff_fence: 2,
            },
        )
        .await
        .expect("handoff succeeds after valid receipt");
    assert_accepted(&handed);
    assert_eq!(handed.revision, 2);
    assert_eq!(
        handed.result.as_ref().map(|r| (r.id.as_str(), r.revision)),
        Some((handoff_id.as_str(), 2))
    );
    assert_eq!(owner_epoch(&daemon), Some((2, ids::ENV_STUDIO.to_owned())));
}

/// A reservation row whose payload SQLite does not store as decodable JSON never stops boot: its record keeps the
/// peer's slot reserved across the restart until an explicit release closes that same slot.
#[tokio::test]
async fn a_reservation_with_an_unreadable_row_survives_boot_and_holds_its_slot_until_released() {
    let local_dir = TestDir::new("res-unreadable-origin");
    let studio_dir = TestDir::new("res-unreadable-studio");
    let clock = clock();
    let local = open_origin(&local_dir, clock.clone()).await;
    install_probe_policy(&local).await;
    let studio = linked_studio(&studio_dir, clock.clone()).await;
    let agent_id = spawn_researcher(&local).await;
    let peer = LoopbackPeer::new(studio.clone());
    peer.drop_next_acks(3);
    local
        .fallback_to_remote_inference(&agent_id, 3, Some(v1::ErrorClass::ProviderOutage), &peer)
        .await
        .expect_err("reservation held for reconciliation");
    let remote_pin = local
        .read(|s| s.get::<v1::Pin>(&agent_id).cloned())
        .expect("remote pin");
    let stopped = local
        .submit(
            &owner(),
            v1::StopAgentRequest {
                meta: meta(entity(&agent_id), 0),
                turn_id: String::new(),
            },
        )
        .await
        .expect("stop");
    assert_accepted(&stopped);
    let leases = || -> Vec<(String, String)> {
        rusqlite::Connection::open(studio.database_path())
            .expect("peer ledger")
            .prepare("SELECT lease_id, state FROM inference_slot_leases ORDER BY lease_id")
            .expect("leases")
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .expect("query")
            .collect::<Result<_, _>>()
            .expect("rows")
    };
    let held = leases();
    let [(lease_id, state)] = held.as_slice() else {
        panic!("the peer holds one slot, got {held:?}");
    };
    assert_eq!(state, "reserved");
    let written = local.read(|s| s.internal.inference_reservations.clone());
    let key = written.keys().next().cloned().expect("reservation");
    let ledger = rusqlite::Connection::open(local.database_path()).expect("ledger");
    let changed = ledger
        .execute(
            "UPDATE outbox SET payload = 'unreadable' WHERE intent_key = ?1",
            [&key],
        )
        .expect("reservation row becomes TEXT");
    assert_eq!(changed, 1);
    drop(ledger);
    shutdown(local);

    let local = open_seeded(&local_dir, clock);
    assert_eq!(
        local.read(|s| s.internal.inference_reservations.clone()),
        written,
        "the reservation record survives the restart unchanged"
    );
    assert!(!local.uncertain_outbox_intents().contains_key(&key));
    let rows = |filter: &str| {
        count(
            &local,
            &format!("SELECT COUNT(*) FROM outbox WHERE intent_key = '{key}' AND {filter}"),
        )
    };
    assert_eq!(rows("state != 'done'"), 1, "boot closes no reservation row");
    assert_eq!(leases(), held, "the same slot is still reserved");

    let peer = LoopbackPeer::new(studio.clone());
    local
        .release_inference_reservation(&agent_id, remote_pin.generation, &peer)
        .await
        .expect("explicit release");
    assert!(local.read(|s| s.internal.inference_reservations.is_empty()));
    assert_eq!(rows("state = 'done'"), 1);
    assert_eq!(
        leases(),
        [(lease_id.clone(), "released".to_owned())],
        "the release closes that slot and creates no other"
    );
}
