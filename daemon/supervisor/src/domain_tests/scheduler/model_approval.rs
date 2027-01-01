mod after_claim;
mod cardless_route;
mod explicit_route;
mod held_route;
mod parked_switch;
mod queue_effects;
mod queued_work;
mod restart_refusals;
mod returned_work;
mod route_during_question;
mod second_blocker;
mod start_gate;
mod start_retries;
mod stop_contract;
mod stopped_work;
mod timed_inbox;

use prost::Message;

use super::*;
use crate::routing::governance;

#[tokio::test]
async fn scarce_model_spawn_parks_in_needs_you_with_model_approval_request() {
    let (daemon, dir) = seeded_daemon("scarce-hold");
    daemon
        .host(|tx| {
            tx.put(v1::FallbackPolicy {
                r#ref: Some(tx.make_ref("policies", "policy-implementer", 1)),
                scope: Some(v1::fallback_policy::Scope::RoleKey("implementer".into())),
                primary: Some(v1::RouteTarget {
                    environment_id: ids::ENV_LOCAL.into(),
                    harness_key: ids::HARNESS_CLAUDE.into(),
                    model_key: "gpt-6.3-astra".into(),
                    pool_key: ids::POOL_CLAUDE.into(),
                    effort_key: None,
                    execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
                }),
                ..Default::default()
            });
            Ok(())
        })
        .await
        .expect("host")
        .expect("put scarce policy");
    let mut request = fresh_spawn("implementer", 1, v1::SpawnAction::Implement);
    request.task_text = Some("parked task".into());
    let receipt = submit_spawn(&daemon, request).await;
    assert_eq!(
        phase(&receipt),
        Some(v1::ReceiptPhase::Accepted),
        "{receipt:?}"
    );
    let child = receipt.result.expect("child ref").id;
    let (state, has_pin, queued, request) = daemon.read(|state| {
        let agent = state.get::<v1::Agent>(&child).expect("agent");
        let request = state
            .tables
            .requests
            .values()
            .find(|request| request.source_id == child)
            .cloned();
        (
            agent.state,
            state.get::<v1::Pin>(&child).is_some(),
            state
                .tables
                .queue_items
                .values()
                .filter(|item| item.thread_id == agent.thread_id)
                .count(),
            request,
        )
    });
    assert_eq!(state, Some(v1::AgentState::NeedsYou as i32));
    assert!(!has_pin, "unapproved route must not be pinned");
    assert_eq!(
        queued, 1,
        "the task is parked, not dropped, before approval"
    );
    let pending_outbox: i64 = daemon
        .query_ledger({
            let child = child.clone();
            move |conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM outbox WHERE kind = 'send_agent' AND target_id = ?1",
                    [child],
                    |row| row.get(0),
                )
                .map_err(Into::into)
            }
        })
        .await
        .expect("pending outbox count");
    assert_eq!(
        pending_outbox, 0,
        "parked task cannot dispatch before approval"
    );
    let request = request.expect("owner request");
    assert!(request.blocking);
    let Some(v1::owner_request::Body::ModelApproval(body)) = request.body else {
        panic!("expected ModelApproval body");
    };
    assert_eq!(body.role_key, "implementer");
    let binding = body.binding.expect("binding");
    assert_eq!(binding.selected_model, "gpt-6.3-astra");
    assert_eq!(binding.account_id, ids::ACCOUNT_CLAUDE_MAX);
    let pending: i64 = daemon
        .query_ledger(move |conn| {
            conn.query_row(
                "SELECT COUNT(*) FROM model_approval_bindings
                     WHERE state = 'pending' AND requester_agent_id = ?1",
                [child],
                |row| row.get(0),
            )
            .map_err(Into::into)
        })
        .await
        .expect("pending binding count");
    assert_eq!(pending, 1);
    drop(daemon);
    let _ = std::fs::remove_dir_all(&dir);
}

const SCARCE_MODEL: &str = "gpt-6.3-astra";

fn claude_route(model: &str) -> v1::RouteTarget {
    v1::RouteTarget {
        environment_id: ids::ENV_LOCAL.into(),
        harness_key: ids::HARNESS_CLAUDE.into(),
        model_key: model.into(),
        pool_key: ids::POOL_CLAUDE.into(),
        effort_key: None,
        execution_mode: Some(RouteExecutionMode::LocalExecution as i32),
    }
}

async fn put_implementer_primary(daemon: &AkortDaemon, model: &'static str) {
    daemon
        .host(move |tx| {
            tx.put(v1::FallbackPolicy {
                r#ref: Some(tx.make_ref("policies", "policy-implementer", 1)),
                scope: Some(v1::fallback_policy::Scope::RoleKey("implementer".into())),
                primary: Some(claude_route(model)),
                ..Default::default()
            });
            Ok(())
        })
        .await
        .expect("host")
        .expect("policy");
}

async fn spawn_implementer(daemon: &AkortDaemon, task: Option<&str>) -> String {
    let mut request = fresh_spawn("implementer", 1, v1::SpawnAction::Implement);
    request.task_text = task.map(str::to_owned);
    let receipt = submit_spawn(daemon, request).await;
    assert_ne!(phase(&receipt), Some(v1::ReceiptPhase::Rejected));
    receipt.result.expect("child").id
}

async fn model_card(daemon: &AkortDaemon, agent: &str) -> (String, v1::ModelApprovalBinding) {
    daemon.read(|state| {
        state
            .rows::<v1::OwnerRequest>()
            .values()
            .filter(|request| request.source_id == agent && request.resolution.is_none())
            .find_map(|request| match request.body.as_ref() {
                Some(v1::owner_request::Body::ModelApproval(body)) => {
                    Some((ref_id(&request.r#ref), body.binding.clone()?))
                }
                _ => None,
            })
            .expect("model approval card")
    })
}

async fn decide(daemon: &AkortDaemon, agent: &str, approve: bool) -> v1::Receipt {
    let (request_id, _) = model_card(daemon, agent).await;
    decide_card(daemon, &request_id, approve).await
}

async fn decide_card(daemon: &AkortDaemon, request_id: &str, approve: bool) -> v1::Receipt {
    let request_id = request_id.to_owned();
    let binding = daemon.read(|state| {
        match state
            .get::<v1::OwnerRequest>(&request_id)
            .and_then(|request| request.body.as_ref())
        {
            Some(v1::owner_request::Body::ModelApproval(body)) => body.binding.clone(),
            _ => None,
        }
        .expect("model approval binding")
    });
    let meta = Some(v1::CommandMeta {
        client_request_id: uuid::Uuid::now_v7().to_string(),
        device_id: "desktop-local".into(),
        target: Some(v1::Target {
            environment_id: ids::ENV_LOCAL.into(),
            ..Default::default()
        }),
        ..Default::default()
    });
    let owner = crate::daemon::Actor::owner();
    if approve {
        daemon
            .submit(
                &owner,
                v1::ApproveModelRequest {
                    meta,
                    request_id,
                    binding: Some(binding),
                },
            )
            .await
    } else {
        daemon
            .submit(&owner, v1::DenyModelRequest { meta, request_id })
            .await
    }
    .expect("decide model")
}

async fn stored_receipt(daemon: &AkortDaemon, command_id: &str) -> v1::Receipt {
    let command_id = command_id.to_owned();
    let bytes: Vec<u8> = daemon
        .query_ledger(move |conn| {
            conn.query_row(
                "SELECT receipt FROM receipts WHERE client_request_id = ?1",
                [command_id],
                |row| row.get(0),
            )
            .map_err(Into::into)
        })
        .await
        .expect("receipt row");
    v1::Receipt::decode(bytes.as_slice()).expect("receipt")
}

async fn send_outbox_count(daemon: &AkortDaemon, agent: &str) -> i64 {
    let agent = agent.to_owned();
    daemon
        .query_ledger(move |conn| {
            conn.query_row(
                "SELECT COUNT(*) FROM outbox WHERE kind = 'send_agent' AND state != 'done' AND target_id = ?1",
                [agent],
                |row| row.get(0),
            )
            .map_err(Into::into)
        })
        .await
        .expect("outbox count")
}

#[tokio::test]
async fn f552_a_model_decision_never_reopens_a_stopped_parked_spawn() {
    for approve in [true, false] {
        let (daemon, dir) = seeded_daemon("f552-stopped-parked");
        put_implementer_primary(&daemon, SCARCE_MODEL).await;
        let child = spawn_implementer(&daemon, Some("parked task")).await;
        assert!(daemon.read(|s| s.get::<v1::Pin>(&child).is_none()));
        let stop = daemon
            .submit(
                &crate::daemon::Actor::owner(),
                v1::StopAgentRequest {
                    meta: Some(v1::CommandMeta {
                        client_request_id: uuid::Uuid::now_v7().to_string(),
                        device_id: "desktop-local".into(),
                        target: Some(v1::Target {
                            environment_id: ids::ENV_LOCAL.into(),
                            entity_id: Some(child.clone()),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .await
            .expect("stop");
        assert_eq!(phase(&stop), Some(v1::ReceiptPhase::Completed));
        let decided = decide(&daemon, &child, approve).await;
        assert_eq!(phase(&decided), Some(v1::ReceiptPhase::Completed));
        let (agent, meta, pin) = daemon.read(|s| {
            (
                s.get::<v1::Agent>(&child).cloned().expect("agent"),
                s.internal.agents.get(&child).cloned().expect("meta"),
                s.get::<v1::Pin>(&child).cloned(),
            )
        });
        assert_eq!(agent_state(&agent), Some(AgentState::Stopped), "{approve}");
        assert!(
            meta.explicit_stop && meta.pending_route.is_none(),
            "{approve}"
        );
        assert!(pin.is_none(), "no pin is installed for a stopped spawn");
        assert_eq!(send_outbox_count(&daemon, &child).await, 0);
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[tokio::test]
async fn f553_f554_decided_route_switch_settles_its_own_receipt_and_leaves_the_agent_idle() {
    for approve in [true, false] {
        let (daemon, dir) = seeded_daemon("f554-route-receipt");
        put_implementer_primary(&daemon, ids::MODEL_CLAUDE_OPUS).await;
        let child = spawn_implementer(&daemon, None).await;
        let (turn, pin_generation) = daemon.active_turn(&child).expect("active turn");
        let turn_generation = daemon.active_turn_generation(&child).expect("turn gen");
        daemon
            .turn_boundary(&child, &turn, turn_generation, pin_generation)
            .await
            .expect("settle first turn");
        daemon
            .host(|tx| {
                governance::put_policy(
                    tx.sql,
                    "implementer",
                    "claude-sonnet",
                    true,
                    None,
                    tx.now.timestamp_millis(),
                )
                .map(|_| ())
                .map_err(|_| issue(IssueCode::Unsupported))
            })
            .await
            .expect("host")
            .expect("gate sonnet");
        let before = daemon.read(|s| s.get::<v1::Pin>(&child).cloned().expect("pin"));
        let other_account = if before.account_key == ids::ACCOUNT_CLAUDE_TEAM {
            ids::ACCOUNT_CLAUDE_MAX
        } else {
            ids::ACCOUNT_CLAUDE_TEAM
        };
        let command_id = uuid::Uuid::now_v7().to_string();
        let switched = daemon
            .submit(
                &crate::daemon::Actor::owner(),
                v1::SetAgentRouteRequest {
                    meta: Some(v1::CommandMeta {
                        client_request_id: command_id.clone(),
                        device_id: "desktop-local".into(),
                        target: Some(v1::Target {
                            environment_id: ids::ENV_LOCAL.into(),
                            entity_id: Some(child.clone()),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }),
                    agent_id: child.clone(),
                    target_route: Some(claude_route("claude-sonnet")),
                    context_policy: Some(ContextPolicy::Keep as i32),
                    apply_timing: Some(RouteApplyTiming::Immediate as i32),
                    expected_generation: before.generation,
                    target_account_key: Some(other_account.into()),
                },
            )
            .await
            .expect("set route");
        assert_eq!(phase(&switched), Some(v1::ReceiptPhase::Accepted));
        let parked = daemon.read(|s| s.internal.agents[&child].pending_route.clone());
        assert_eq!(
            parked.map(|pending| pending.command_id),
            Some(command_id.clone()),
            "the parked switch keeps its own receipt id"
        );
        decide(&daemon, &child, approve).await;
        let (agent, meta, pin) = daemon.read(|s| {
            (
                s.get::<v1::Agent>(&child).cloned().expect("agent"),
                s.internal.agents.get(&child).cloned().expect("meta"),
                s.get::<v1::Pin>(&child).cloned().expect("pin"),
            )
        });
        let receipt = stored_receipt(&daemon, &command_id).await;
        if approve {
            assert_eq!(
                pin.route.as_ref().map(|r| r.model_key.as_str()),
                Some("claude-sonnet")
            );
            assert_eq!(phase(&receipt), Some(v1::ReceiptPhase::Completed));
            assert_eq!(receipt.revision, pin.generation);
        } else {
            assert_eq!(pin, before, "a denied switch keeps the current pin");
            assert_eq!(rejected_with(&receipt), Some(IssueCode::GateBlocked));
        }
        assert!(meta.pending_route.is_none());
        assert_eq!(agent_state(&agent), Some(AgentState::Waiting), "{approve}");
        assert!(meta.turn_settled, "the next Send is not refused as busy");
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
