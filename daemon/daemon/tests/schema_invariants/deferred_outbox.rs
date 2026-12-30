use akort_daemon_kernel::Io;
use akort_daemon_kernel::identity::Actor;
use akort_daemon_mission::mission::{
    AgentDispatch, AgentOutboxPayload, AgentOutboxReport, AgentRunner, DispatchAck, DispatchError,
    ReconcileOutcome, restart_intent_key,
};
use akort_daemon_runtime::daemon::AkortDaemon;
use akort_daemon_runtime::fixture::ids;
use akort_proto::v1;
use rusqlite::params;

use super::support::{DEVICE_A, DEVICE_B, PRINCIPAL_SHARED, register_shared_devices};
use crate::common::*;

async fn shared_devices(daemon: &AkortDaemon) -> [Actor; 2] {
    register_shared_devices(daemon).await;
    [(DEVICE_A, "secret-device-a"), (DEVICE_B, "secret-device-b")].map(|(device, secret)| {
        daemon
            .authenticate(Some(PRINCIPAL_SHARED), Some(device), Some(secret), false)
            .expect("authenticate a paired device")
    })
}

fn two_running_pinned_agents(daemon: &AkortDaemon) -> [String; 2] {
    let running: Vec<String> = daemon.read(|s| {
        s.tables
            .agents
            .iter()
            .filter(|(id, a)| {
                a.state == Some(v1::AgentState::Running as i32)
                    && (a.execution_environment_id.is_empty()
                        || a.execution_environment_id == ids::ENV_LOCAL)
                    && s.get::<v1::Pin>(id).is_some()
                    && s.internal
                        .agents
                        .get(*id)
                        .is_some_and(|m| !m.turn_settled && !m.turn_id.is_empty())
            })
            .map(|(id, _)| id.clone())
            .take(2)
            .collect()
    });
    running.try_into().expect("two running pinned agents")
}

async fn lookup_phase(daemon: &AkortDaemon, actor: &Actor, request_id: &str) -> v1::ReceiptPhase {
    let query = v1::ReceiptQuery {
        environment_id: ids::ENV_LOCAL.into(),
        device_id: actor.device.clone(),
        client_request_id: request_id.to_owned(),
    };
    match daemon
        .get_receipt(actor, query)
        .await
        .expect("get_receipt")
        .lookup
    {
        Some(v1::receipt_lookup::Lookup::Receipt(receipt)) => phase(&receipt),
        other => panic!("expected receipt, got {other:?}"),
    }
}

#[tokio::test]
async fn deferred_outbox_and_route_switch_settlement_are_device_scoped() {
    let dir = TestDir::new("deferred-device-settle");
    let daemon = open_seeded(&dir, clock());

    let [device_a, device_b] = shared_devices(&daemon).await;
    assert_eq!(device_a, Actor::device(PRINCIPAL_SHARED, DEVICE_A));
    assert_eq!(device_b, Actor::device(PRINCIPAL_SHARED, DEVICE_B));

    let [agent_a, agent_b] = two_running_pinned_agents(&daemon);

    let agent_target = |agent_id: &str| {
        daemon.read(|s| {
            let agent = s.get::<v1::Agent>(agent_id).expect("agent");
            let mission_id = s
                .internal
                .agents
                .get(agent_id)
                .map(|m| m.mission_id.clone())
                .filter(|m| !m.is_empty());
            v1::Target {
                environment_id: ids::ENV_LOCAL.into(),
                mission_id,
                thread_id: Some(agent.thread_id.clone()),
                entity_id: Some(agent_id.to_owned()),
                ..Default::default()
            }
        })
    };
    let target_a = agent_target(&agent_a);
    let target_b = agent_target(&agent_b);

    let stage_for = |device_id: &str, target: v1::Target, body: &str| {
        let bytes = body.as_bytes().to_vec();
        v1::StageBatchRequest {
            meta: Some(v1::CommandMeta {
                client_request_id: rid(),
                target: Some(target),
                expected_revision: 0,
                device_id: device_id.to_owned(),
            }),
            batch_id: rid(),
            purpose: Some(v1::StagePurpose::MessageBody as i32),
            ordinal: 0,
            chunk: bytes.clone(),
            final_chunk: true,
            digest: akort_daemon_kernel::staging::digest(&bytes),
        }
    };

    struct SelectiveRunner {
        settle_agent: String,
        permanent_fail: bool,
    }
    impl AgentRunner for SelectiveRunner {
        fn dispatch(&self, intent: AgentDispatch) -> Io<'_, Result<DispatchAck, DispatchError>> {
            let matches_target = intent.agent_id == self.settle_agent;
            let permanent_fail = self.permanent_fail;
            let key = intent.intent_key;
            Box::pin(async move {
                if !matches_target {
                    return Err(DispatchError::Transient("defer device B".into()));
                }
                if permanent_fail {
                    Err(DispatchError::Permanent("fail device A".into()))
                } else {
                    Ok(DispatchAck::new(format!("ack-{key}")))
                }
            })
        }
        fn reconcile(&self, _intent_key: &str) -> Io<'_, Result<ReconcileOutcome, DispatchError>> {
            Box::pin(async { Ok(ReconcileOutcome::NotExecuted) })
        }
    }

    let turn_a_initial = daemon.active_turn(&agent_a).expect("active turn a").0;
    let turn_b_initial = daemon.active_turn(&agent_b).expect("active turn b").0;
    let msg_a_ref = daemon
        .submit(
            &device_a,
            stage_for(DEVICE_A, target_a.clone(), "steer-from-a"),
        )
        .await
        .expect("stage a")
        .result
        .expect("staged ref a");
    let msg_b_ref = daemon
        .submit(
            &device_b,
            stage_for(DEVICE_B, target_b.clone(), "steer-from-b"),
        )
        .await
        .expect("stage b")
        .result
        .expect("staged ref b");

    let shared_steer_rid = rid();
    let steer_a = daemon
        .submit(
            &device_a,
            v1::SteerRequest {
                meta: Some(v1::CommandMeta {
                    client_request_id: shared_steer_rid.clone(),
                    target: Some(target_a.clone()),
                    expected_revision: 0,
                    device_id: DEVICE_A.into(),
                }),
                turn_id: turn_a_initial,
                method: Some(v1::SteerMethod::SendNow as i32),
                message_ref: Some(msg_a_ref),
                promote_item_id: None,
            },
        )
        .await
        .expect("device A steer");
    assert_eq!(phase(&steer_a), v1::ReceiptPhase::Accepted);

    let steer_b = daemon
        .submit(
            &device_b,
            v1::SteerRequest {
                meta: Some(v1::CommandMeta {
                    client_request_id: shared_steer_rid.clone(),
                    target: Some(target_b.clone()),
                    expected_revision: 0,
                    device_id: DEVICE_B.into(),
                }),
                turn_id: turn_b_initial.clone(),
                method: Some(v1::SteerMethod::SendNow as i32),
                message_ref: Some(msg_b_ref),
                promote_item_id: None,
            },
        )
        .await
        .expect("device B steer");
    assert_eq!(phase(&steer_b), v1::ReceiptPhase::Accepted);

    let steer_report = daemon
        .drain_agent_outbox(&SelectiveRunner {
            settle_agent: agent_a.clone(),
            permanent_fail: false,
        })
        .await
        .expect("drain steer");
    assert_eq!(
        steer_report,
        AgentOutboxReport {
            claimed: 2,
            settled: 1,
            retryable: 1,
            failed: 0,
            retried: 0,
            uncertain: 0,
        }
    );
    assert_eq!(
        lookup_phase(&daemon, &device_a, &shared_steer_rid).await,
        v1::ReceiptPhase::Completed
    );
    assert_eq!(
        lookup_phase(&daemon, &device_b, &shared_steer_rid).await,
        v1::ReceiptPhase::Accepted
    );

    let shared_restart_rid = rid();
    let restart_a = daemon
        .submit(
            &device_a,
            v1::RestartAgentRequest {
                meta: Some(v1::CommandMeta {
                    client_request_id: shared_restart_rid.clone(),
                    target: Some(entity(&agent_a)),
                    expected_revision: 0,
                    device_id: DEVICE_A.into(),
                }),
                context_policy: Some(v1::ContextPolicy::Keep as i32),
            },
        )
        .await
        .expect("device A restart");
    assert_eq!(phase(&restart_a), v1::ReceiptPhase::Accepted);

    let restart_b = daemon
        .submit(
            &device_b,
            v1::RestartAgentRequest {
                meta: Some(v1::CommandMeta {
                    client_request_id: shared_restart_rid.clone(),
                    target: Some(entity(&agent_b)),
                    expected_revision: 0,
                    device_id: DEVICE_B.into(),
                }),
                context_policy: Some(v1::ContextPolicy::Keep as i32),
            },
        )
        .await
        .expect("device B restart");
    assert_eq!(phase(&restart_b), v1::ReceiptPhase::Accepted);

    let restart_report = daemon
        .drain_agent_outbox(&SelectiveRunner {
            settle_agent: agent_a.clone(),
            permanent_fail: true,
        })
        .await
        .expect("drain restart");
    // Stale-intent rule: device B's Steer, superseded by its later Restart, settles stale as a second failure.
    assert_eq!(restart_report.failed, 2);
    assert_eq!(
        lookup_phase(&daemon, &device_b, &shared_steer_rid).await,
        v1::ReceiptPhase::Failed
    );
    assert_eq!(
        lookup_phase(&daemon, &device_a, &shared_restart_rid).await,
        v1::ReceiptPhase::Failed
    );
    assert_eq!(
        lookup_phase(&daemon, &device_b, &shared_restart_rid).await,
        v1::ReceiptPhase::Accepted
    );

    let codex_route = v1::RouteTarget {
        environment_id: ids::ENV_LOCAL.into(),
        harness_key: ids::HARNESS_CODEX.into(),
        model_key: ids::MODEL_GPT5.into(),
        pool_key: ids::POOL_CODEX_ATLAS.into(),
        effort_key: None,
        execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
    };
    // OD2 settled A's failed restart turn; reopen it so the next-turn route is deferred as before.
    let reopen_a = agent_a.clone();
    daemon
        .host(move |tx| {
            tx.internal()
                .agents
                .get_mut(&reopen_a)
                .expect("meta a")
                .turn_settled = false;
            let mut agent = tx.get::<v1::Agent>(&reopen_a).cloned().expect("agent a");
            agent.state = Some(v1::AgentState::Running as i32);
            tx.put(agent);
            Ok(())
        })
        .await
        .expect("host")
        .expect("reopen a");
    let gen_a = daemon.read(|s| s.get::<v1::Pin>(&agent_a).expect("pin a").generation);
    let gen_b = daemon.read(|s| s.get::<v1::Pin>(&agent_b).expect("pin b").generation);
    let shared_route_rid = rid();

    let route_a = daemon
        .submit(
            &device_a,
            v1::SetAgentRouteRequest {
                meta: Some(v1::CommandMeta {
                    client_request_id: shared_route_rid.clone(),
                    target: Some(entity(&agent_a)),
                    expected_revision: 0,
                    device_id: DEVICE_A.into(),
                }),
                agent_id: agent_a.clone(),
                target_route: Some(codex_route.clone()),
                context_policy: Some(v1::ContextPolicy::Compact as i32),
                apply_timing: Some(v1::RouteApplyTiming::NextTurn as i32),
                expected_generation: gen_a,
                target_account_key: Some(ids::ACCOUNT_CODEX_TEAM.into()),
            },
        )
        .await
        .expect("device A next-turn route");
    assert_eq!(phase(&route_a), v1::ReceiptPhase::Accepted);

    let route_b = daemon
        .submit(
            &device_b,
            v1::SetAgentRouteRequest {
                meta: Some(v1::CommandMeta {
                    client_request_id: shared_route_rid.clone(),
                    target: Some(entity(&agent_b)),
                    expected_revision: 0,
                    device_id: DEVICE_B.into(),
                }),
                agent_id: agent_b.clone(),
                // B already runs on `codex_route`, where an identical target is a Completed no-op; change effort so B defers a real switch.
                target_route: Some(v1::RouteTarget {
                    effort_key: Some("high".into()),
                    ..codex_route.clone()
                }),
                context_policy: Some(v1::ContextPolicy::Compact as i32),
                apply_timing: Some(v1::RouteApplyTiming::NextTurn as i32),
                expected_generation: gen_b,
                target_account_key: Some(ids::ACCOUNT_CODEX_TEAM.into()),
            },
        )
        .await
        .expect("device B next-turn route");
    assert_eq!(phase(&route_b), v1::ReceiptPhase::Accepted);

    let (turn_a, turn_gen_a) = daemon.read(|s| {
        let meta = s.internal.agents.get(&agent_a).expect("meta a");
        (meta.turn_id.clone(), meta.turn_generation)
    });
    let applied = daemon
        .turn_boundary(&agent_a, &turn_a, turn_gen_a, gen_a)
        .await
        .expect("turn boundary for agent_a");
    assert!(applied.is_some());
    assert_eq!(
        lookup_phase(&daemon, &device_a, &shared_route_rid).await,
        v1::ReceiptPhase::Completed
    );
    assert_eq!(
        lookup_phase(&daemon, &device_b, &shared_route_rid).await,
        v1::ReceiptPhase::Accepted
    );

    let shared_superseded_rid = rid();
    let restart_a_for_reject = daemon
        .submit(
            &device_a,
            v1::RestartAgentRequest {
                meta: Some(v1::CommandMeta {
                    client_request_id: rid(),
                    target: Some(entity(&agent_a)),
                    expected_revision: 0,
                    device_id: DEVICE_A.into(),
                }),
                context_policy: Some(v1::ContextPolicy::Keep as i32),
            },
        )
        .await
        .expect("reset turn_settled on agent_a");
    assert_eq!(phase(&restart_a_for_reject), v1::ReceiptPhase::Accepted);
    let gen_a_next = daemon.read(|s| s.get::<v1::Pin>(&agent_a).expect("pin a").generation);

    let pending_a_reject = daemon
        .submit(
            &device_a,
            v1::SetAgentRouteRequest {
                meta: Some(v1::CommandMeta {
                    client_request_id: shared_superseded_rid.clone(),
                    target: Some(entity(&agent_a)),
                    expected_revision: 0,
                    device_id: DEVICE_A.into(),
                }),
                agent_id: agent_a.clone(),
                // A now runs on `codex_route`; an effort change keeps this a real switch that can be superseded.
                target_route: Some(v1::RouteTarget {
                    effort_key: Some("high".into()),
                    ..codex_route.clone()
                }),
                context_policy: Some(v1::ContextPolicy::Compact as i32),
                apply_timing: Some(v1::RouteApplyTiming::NextTurn as i32),
                expected_generation: gen_a_next,
                target_account_key: Some(ids::ACCOUNT_CODEX_TEAM.into()),
            },
        )
        .await
        .expect("device A pending route to be superseded");
    assert_eq!(phase(&pending_a_reject), v1::ReceiptPhase::Accepted);

    let turn_b_current = daemon.active_turn(&agent_b).expect("active turn b").0;
    let msg_b_keep_ref = daemon
        .submit(
            &device_b,
            stage_for(DEVICE_B, target_b.clone(), "keep-accepted-on-b"),
        )
        .await
        .expect("stage b keep")
        .result
        .expect("staged ref b keep");
    let pending_b_keep = daemon
        .submit(
            &device_b,
            v1::SteerRequest {
                meta: Some(v1::CommandMeta {
                    client_request_id: shared_superseded_rid.clone(),
                    target: Some(target_b.clone()),
                    expected_revision: 0,
                    device_id: DEVICE_B.into(),
                }),
                turn_id: turn_b_current,
                method: Some(v1::SteerMethod::SendNow as i32),
                message_ref: Some(msg_b_keep_ref),
                promote_item_id: None,
            },
        )
        .await
        .expect("device B steer sharing superseded rid");
    assert_eq!(phase(&pending_b_keep), v1::ReceiptPhase::Accepted);

    let superseding_a = daemon
        .submit(
            &device_a,
            v1::SetAgentRouteRequest {
                meta: Some(v1::CommandMeta {
                    client_request_id: rid(),
                    target: Some(entity(&agent_a)),
                    expected_revision: 0,
                    device_id: DEVICE_A.into(),
                }),
                agent_id: agent_a.clone(),
                target_route: Some(codex_route),
                context_policy: Some(v1::ContextPolicy::Fresh as i32),
                apply_timing: Some(v1::RouteApplyTiming::NextTurn as i32),
                expected_generation: gen_a_next,
                target_account_key: Some(ids::ACCOUNT_NORTH.into()),
            },
        )
        .await
        .expect("device A supersedes its pending route");
    assert_eq!(phase(&superseding_a), v1::ReceiptPhase::Accepted);
    assert_eq!(
        lookup_phase(&daemon, &device_a, &shared_superseded_rid).await,
        v1::ReceiptPhase::Rejected
    );
    assert_eq!(
        lookup_phase(&daemon, &device_b, &shared_superseded_rid).await,
        v1::ReceiptPhase::Accepted
    );

    let shared_reconcile_rid = rid();
    let rec_a = daemon
        .submit(
            &device_a,
            v1::RestartAgentRequest {
                meta: Some(v1::CommandMeta {
                    client_request_id: shared_reconcile_rid.clone(),
                    target: Some(entity(&agent_a)),
                    expected_revision: 0,
                    device_id: DEVICE_A.into(),
                }),
                context_policy: Some(v1::ContextPolicy::Keep as i32),
            },
        )
        .await
        .expect("device A restart for reconcile");
    assert_eq!(phase(&rec_a), v1::ReceiptPhase::Accepted);
    let rec_b = daemon
        .submit(
            &device_b,
            v1::RestartAgentRequest {
                meta: Some(v1::CommandMeta {
                    client_request_id: shared_reconcile_rid.clone(),
                    target: Some(entity(&agent_b)),
                    expected_revision: 0,
                    device_id: DEVICE_B.into(),
                }),
                context_policy: Some(v1::ContextPolicy::Keep as i32),
            },
        )
        .await
        .expect("device B restart for reconcile");
    assert_eq!(phase(&rec_b), v1::ReceiptPhase::Accepted);

    let reconcile_key_a =
        restart_intent_key(&agent_a, PRINCIPAL_SHARED, DEVICE_A, &shared_reconcile_rid);
    let reconcile_key_sql = reconcile_key_a.clone();
    daemon
        .host(move |tx| {
            tx.sql
                .execute(
                    "UPDATE outbox SET state = 'claimed', claim_generation = 1 WHERE intent_key = ?1",
                    params![reconcile_key_sql],
                )
                .expect("mark claimed");
            Ok(())
        })
        .await
        .expect("host")
        .expect("claimed");

    struct ReconcileConfirmRunner {
        confirm_key: String,
    }
    impl AgentRunner for ReconcileConfirmRunner {
        fn dispatch(&self, _intent: AgentDispatch) -> Io<'_, Result<DispatchAck, DispatchError>> {
            Box::pin(async { Err(DispatchError::Transient("defer pending".into())) })
        }
        fn reconcile(&self, intent_key: &str) -> Io<'_, Result<ReconcileOutcome, DispatchError>> {
            let matched = intent_key == self.confirm_key;
            let key = intent_key.to_owned();
            Box::pin(async move {
                if matched {
                    Ok(ReconcileOutcome::Confirmed(DispatchAck::new(format!(
                        "confirmed-{key}"
                    ))))
                } else {
                    Ok(ReconcileOutcome::NotExecuted)
                }
            })
        }
    }

    let reconcile_report = daemon
        .drain_agent_outbox(&ReconcileConfirmRunner {
            confirm_key: reconcile_key_a,
        })
        .await
        .expect("drain reconcile");
    assert_eq!(reconcile_report.settled, 1);
    assert_eq!(
        lookup_phase(&daemon, &device_a, &shared_reconcile_rid).await,
        v1::ReceiptPhase::Completed
    );
    assert_eq!(
        lookup_phase(&daemon, &device_b, &shared_reconcile_rid).await,
        v1::ReceiptPhase::Accepted
    );

    let deviceless_key = format!("restart:{agent_a}:deviceless");
    let mut deviceless_payload = serde_json::to_value(AgentOutboxPayload::RestartAgent {
        agent_id: agent_a.clone(),
        thread_id: daemon.read(|s| s.get::<v1::Agent>(&agent_a).expect("a").thread_id.clone()),
        turn_id: "turn-deviceless".into(),
        turn_generation: 1,
        context_policy: v1::ContextPolicy::Keep as i32,
        command_id: shared_reconcile_rid.clone(),
        actor: PRINCIPAL_SHARED.into(),
        device_id: String::new(),
        target_bytes: Vec::new(),
        result_ref_bytes: Vec::new(),
        revision: 99,
    })
    .expect("serialize a payload without a device");
    deviceless_payload["origin"] = serde_json::json!({ "turn_gen": 1, "pin_gen": 1 });
    let deviceless_payload = deviceless_payload.to_string().into_bytes();
    let deviceless_key_sql = deviceless_key.clone();
    daemon
        .host(move |tx| {
            tx.sql
                .execute(
                    "INSERT INTO outbox (intent_key, kind, target_kind, target_id, payload, state, claim_generation, created_cursor)
                     VALUES (?1, 'restart_agent', 'agents', ?2, ?3, 'claimed', 1, 1)",
                    params![deviceless_key_sql, agent_a, deviceless_payload],
                )
                .expect("insert claimed row");
            Ok(())
        })
        .await
        .expect("host")
        .expect("insert claimed");
    let deviceless_report = daemon
        .drain_agent_outbox(&ReconcileConfirmRunner {
            confirm_key: deviceless_key.clone(),
        })
        .await
        .expect("one refused payload never blocks the drain");
    assert_eq!(deviceless_report.settled, 0);
    assert!(
        daemon.read(|s| s
            .internal
            .uncertain_outbox_intents
            .contains_key(&deviceless_key)),
        "a payload that names an actor but no device is held for the Owner"
    );
    assert_eq!(
        lookup_phase(&daemon, &device_b, &shared_reconcile_rid).await,
        v1::ReceiptPhase::Accepted,
        "a payload without a device never settles another device's receipt"
    );

    shutdown(daemon);
}

#[tokio::test]
async fn stopping_an_agent_rejects_only_its_own_deferred_route() {
    let dir = TestDir::new("deferred-route-stop");
    let daemon = open_seeded(&dir, clock());
    let devices = shared_devices(&daemon).await;
    let agents = two_running_pinned_agents(&daemon);
    let shared_rid = rid();
    for (device, agent) in devices.iter().zip(&agents) {
        let deferred = daemon
            .submit(
                device,
                v1::SetAgentRouteRequest {
                    meta: Some(v1::CommandMeta {
                        client_request_id: shared_rid.clone(),
                        target: Some(entity(agent)),
                        expected_revision: 0,
                        device_id: device.device.clone(),
                    }),
                    agent_id: agent.clone(),
                    target_route: Some(v1::RouteTarget {
                        environment_id: ids::ENV_LOCAL.into(),
                        harness_key: ids::HARNESS_CODEX.into(),
                        model_key: ids::MODEL_GPT5.into(),
                        pool_key: ids::POOL_CODEX_ATLAS.into(),
                        effort_key: Some("high".into()),
                        execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
                    }),
                    context_policy: Some(v1::ContextPolicy::Compact as i32),
                    apply_timing: Some(v1::RouteApplyTiming::NextTurn as i32),
                    expected_generation: daemon
                        .read(|s| s.get::<v1::Pin>(agent).expect("pin").generation),
                    target_account_key: Some(ids::ACCOUNT_CODEX_TEAM.into()),
                },
            )
            .await
            .expect("next-turn route");
        assert_eq!(phase(&deferred), v1::ReceiptPhase::Accepted);
    }

    let stopped = daemon
        .submit(
            &devices[0],
            v1::StopAgentRequest {
                meta: Some(v1::CommandMeta {
                    client_request_id: rid(),
                    target: Some(entity(&agents[0])),
                    expected_revision: 0,
                    device_id: DEVICE_A.into(),
                }),
                turn_id: daemon.active_turn(&agents[0]).expect("active turn").0,
            },
        )
        .await
        .expect("stop");
    assert_eq!(phase(&stopped), v1::ReceiptPhase::Completed);
    assert_eq!(
        lookup_phase(&daemon, &devices[0], &shared_rid).await,
        v1::ReceiptPhase::Rejected
    );
    assert_eq!(
        lookup_phase(&daemon, &devices[1], &shared_rid).await,
        v1::ReceiptPhase::Accepted
    );
    shutdown(daemon);
}
