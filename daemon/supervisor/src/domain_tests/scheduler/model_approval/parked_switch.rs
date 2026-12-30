use rusqlite::params;

use super::*;
use crate::scheduler::test_support::parked_route_for_approval;

/// Parks an Immediate switch to gated `claude-sonnet` behind an owner card; returns (child, pin before, command id).
pub(super) async fn park_gated_route_switch(daemon: &AkortDaemon) -> (String, v1::Pin, String) {
    let (child, before) = idle_beside_a_gated_model(daemon).await;
    let command_id = submit_gated_switch(daemon, &child, &before).await;
    (child, before, command_id)
}

/// An idle implementer on Opus, with `claude-sonnet` behind owner approval.
pub(super) async fn idle_beside_a_gated_model(daemon: &AkortDaemon) -> (String, v1::Pin) {
    put_implementer_primary(daemon, ids::MODEL_CLAUDE_OPUS).await;
    let child = spawn_implementer(daemon, None).await;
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
    (child, before)
}

/// Submits an Immediate switch of `child` to gated `claude-sonnet` and asserts it parks; returns its command id.
pub(super) async fn submit_gated_switch(
    daemon: &AkortDaemon,
    child: &str,
    before: &v1::Pin,
) -> String {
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
                        entity_id: Some(child.to_owned()),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                agent_id: child.to_owned(),
                target_route: Some(claude_route("claude-sonnet")),
                context_policy: Some(ContextPolicy::Keep as i32),
                apply_timing: Some(RouteApplyTiming::Immediate as i32),
                expected_generation: before.generation,
                target_account_key: Some(before.account_key.clone()),
            },
        )
        .await
        .expect("set route");
    assert_eq!(phase(&switched), Some(v1::ReceiptPhase::Accepted));
    command_id
}

#[tokio::test]
async fn f562_a_rollover_while_parked_settles_the_old_switch_as_a_revision_conflict() {
    let (daemon, dir) = seeded_daemon("f562-gen-fence");
    let (child, before, command_id) = park_gated_route_switch(&daemon).await;
    let rolled = daemon
        .host({
            let child = child.clone();
            let before = before.clone();
            move |tx| {
                install_pin(
                    tx,
                    &child,
                    before.route.clone().expect("route"),
                    &before.account_key,
                    RouteEventKind::Rollover,
                    None,
                    "test_rollover",
                )
            }
        })
        .await
        .expect("host")
        .expect("rollover");
    assert_eq!(rolled.generation, before.generation + 1);
    decide(&daemon, &child, true).await;
    let (agent, meta, pin) = daemon.read(|s| {
        (
            s.get::<v1::Agent>(&child).cloned().expect("agent"),
            s.internal.agents.get(&child).cloned().expect("meta"),
            s.get::<v1::Pin>(&child).cloned().expect("pin"),
        )
    });
    assert_eq!(pin, rolled, "the moved pin is preserved");
    assert_eq!(
        pin.route.as_ref().map(|r| r.model_key.as_str()),
        Some(ids::MODEL_CLAUDE_OPUS)
    );
    let receipt = stored_receipt(&daemon, &command_id).await;
    assert_eq!(rejected_with(&receipt), Some(IssueCode::RevisionConflict));
    assert_eq!(receipt.revision, rolled.generation);
    assert!(meta.pending_route.is_none());
    assert_eq!(agent_state(&agent), Some(AgentState::Waiting));
    daemon.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn f562_a_card_for_a_different_route_spec_or_role_never_matches_the_parked_switch() {
    let (daemon, dir) = seeded_daemon("f562-exact-binding");
    let (child, _, _) = park_gated_route_switch(&daemon).await;
    let (approval_id, binding) = model_card(&daemon, &child).await;
    let matched = daemon
        .host({
            let child = child.clone();
            move |tx| {
                let rebind = |tx: &mut Tx, binding: v1::ModelApprovalBinding| {
                    let mut request = tx
                        .get::<v1::OwnerRequest>(&approval_id)
                        .cloned()
                        .expect("card");
                    if let Some(v1::owner_request::Body::ModelApproval(body)) =
                        request.body.as_mut()
                    {
                        body.binding = Some(binding);
                    }
                    tx.put(request);
                    parked_route_for_approval(tx, &child, &approval_id, true).is_some()
                };
                let exact = rebind(tx, binding.clone());
                let mut other_pool = claude_route("claude-sonnet");
                other_pool.pool_key = format!("{}-other", other_pool.pool_key);
                let foreign = governance::ApprovalTuple::new(
                    &other_pool,
                    &other_pool.harness_key,
                    &binding.account_id,
                    None,
                    binding.account_generation,
                    binding.policy_revision,
                )
                .expect("tuple");
                let pool = rebind(
                    tx,
                    v1::ModelApprovalBinding {
                        route_spec: foreign.route_spec().to_owned(),
                        ..binding.clone()
                    },
                );
                let role = rebind(
                    tx,
                    v1::ModelApprovalBinding {
                        role_key: "reviewer".into(),
                        ..binding.clone()
                    },
                );
                Ok((exact, pool, role))
            }
        })
        .await
        .expect("host")
        .expect("match");
    assert_eq!(matched, (true, false, false));
    daemon.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

/// Re-parks the gated switch as a Local /v1 one carded at one endpoint, then moves (`Some`) or retires (`None`) it;
/// returns whether an approval and a denial would still match the parked switch.
async fn park_local_v1_then_move_endpoint(
    daemon: &AkortDaemon,
    child: &str,
    moved_to: Option<&'static str>,
) -> (bool, bool) {
    let (approval_id, _) = model_card(daemon, child).await;
    repark_card_as_local_v1(daemon, child, &approval_id, moved_to).await
}

async fn repark_card_as_local_v1(
    daemon: &AkortDaemon,
    child: &str,
    approval_id: &str,
    moved_to: Option<&'static str>,
) -> (bool, bool) {
    let child = child.to_owned();
    let approval_id = approval_id.to_owned();
    daemon
        .host(move |tx| {
            let binding = match tx
                .get::<v1::OwnerRequest>(&approval_id)
                .and_then(|request| request.body.as_ref())
            {
                Some(v1::owner_request::Body::ModelApproval(body)) => body.binding.clone(),
                _ => None,
            }
            .expect("binding");
            const ACCOUNT: &str = "account-local-v1";
            let endpoint = |url: &str| crate::state::AccountEndpoint {
                url: url.into(),
                secret: None,
            };
            let route = v1::RouteTarget {
                harness_key: ids::HARNESS_LOCAL_V1.into(),
                pool_key: "pool-local-v1".into(),
                ..claude_route("claude-sonnet")
            };
            let carded = governance::ApprovalTuple::new(
                &route,
                governance::LOCAL_V1_ADAPTER,
                ACCOUNT,
                Some(&governance::endpoint_fingerprint(&endpoint(
                    "https://gpu-a.internal/v1",
                ))),
                binding.account_generation,
                binding.policy_revision,
            )
            .expect("local tuple");
            let meta = tx.internal().agents.get_mut(&child).expect("meta");
            let pending = meta.pending_route.as_mut().expect("parked");
            pending.route_bytes = route.encode_to_vec();
            pending.account_key = Some(ACCOUNT.into());
            let mut request = tx
                .get::<v1::OwnerRequest>(&approval_id)
                .cloned()
                .expect("card");
            if let Some(v1::owner_request::Body::ModelApproval(body)) = request.body.as_mut() {
                body.binding = Some(v1::ModelApprovalBinding {
                    route_spec: carded.route_spec().to_owned(),
                    account_id: ACCOUNT.into(),
                    ..binding
                });
            }
            tx.put(request);
            // F573: seed an enabled account_sources row at the carded generation so approval mismatch tests the moved endpoint itself.
            tx.sql
                .execute(
                    "INSERT INTO account_sources (account_id, provider, provider_account_id,
                           source_kind, priority, enabled, refresh_owner, home_path, base_url,
                           secret_ref, generation, created_at_ms, updated_at_ms)
                         VALUES (?1, 'local_v1', 'legacy:account-local-v1', 'custom', 100, 1, 'none',
                                 NULL, 'https://gpu-a.internal/v1', NULL, ?2, 1, 1)",
                    params![ACCOUNT, binding.account_generation as i64],
                )
                .map_err(|_| issue(IssueCode::Unsupported))?;
            let endpoints = &mut tx.internal().route_endpoints;
            match moved_to {
                Some(url) => endpoints.insert(ACCOUNT.into(), endpoint(url)),
                None => endpoints.remove(ACCOUNT),
            };
            Ok((
                parked_route_for_approval(tx, &child, &approval_id, true).is_some(),
                parked_route_for_approval(tx, &child, &approval_id, false).is_some(),
            ))
        })
        .await
        .expect("host")
        .expect("re-park")
}

#[tokio::test]
async fn f566_a_denial_settles_a_local_v1_switch_after_its_endpoint_moved_or_retired() {
    for moved_to in [Some("https://gpu-b.internal/v1"), None] {
        let (daemon, dir) = seeded_daemon("f566-deny-moved");
        let (child, before, command_id) = park_gated_route_switch(&daemon).await;
        let matches = park_local_v1_then_move_endpoint(&daemon, &child, moved_to).await;
        assert_eq!(
            matches,
            (false, true),
            "only a denial outlives the endpoint ({moved_to:?})"
        );
        decide(&daemon, &child, false).await;
        let (meta, pin) = daemon.read(|s| {
            (
                s.internal.agents.get(&child).cloned().expect("meta"),
                s.get::<v1::Pin>(&child).cloned().expect("pin"),
            )
        });
        assert!(meta.pending_route.is_none(), "{moved_to:?}");
        assert_eq!(pin, before, "a denied switch keeps the current pin");
        let receipt = stored_receipt(&daemon, &command_id).await;
        assert_eq!(rejected_with(&receipt), Some(IssueCode::GateBlocked));
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[tokio::test]
async fn f566_a_denial_after_endpoint_change_and_rollover_is_a_revision_conflict() {
    let (daemon, dir) = seeded_daemon("f566-deny-rollover");
    let (child, before, command_id) = park_gated_route_switch(&daemon).await;
    let matches =
        park_local_v1_then_move_endpoint(&daemon, &child, Some("https://gpu-b.internal/v1")).await;
    assert_eq!(matches, (false, true));
    let rolled = daemon
        .host({
            let child = child.clone();
            let before = before.clone();
            move |tx| {
                install_pin(
                    tx,
                    &child,
                    before.route.clone().expect("route"),
                    &before.account_key,
                    RouteEventKind::Rollover,
                    None,
                    "test_rollover",
                )
            }
        })
        .await
        .expect("host")
        .expect("rollover");
    decide(&daemon, &child, false).await;
    let (meta, pin) = daemon.read(|s| {
        (
            s.internal.agents.get(&child).cloned().expect("meta"),
            s.get::<v1::Pin>(&child).cloned().expect("pin"),
        )
    });
    assert_eq!(pin, rolled, "the moved pin is preserved");
    assert!(meta.pending_route.is_none());
    let receipt = stored_receipt(&daemon, &command_id).await;
    assert_eq!(rejected_with(&receipt), Some(IssueCode::RevisionConflict));
    assert_eq!(receipt.revision, rolled.generation);
    daemon.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

/// Parks switch A, rotates the account source (as a Local /v1 endpoint change does), then re-requests it as switch B.
/// Returns (child, pin before, A's command id, card A, B's command id, card B); card A stays open.
async fn park_switch_twice_across_rotation(
    daemon: &AkortDaemon,
) -> (String, v1::Pin, String, String, String, String) {
    let (child, before, command_a) = park_gated_route_switch(daemon).await;
    let (card_a, _) = model_card(daemon, &child).await;
    let account = before.account_key.clone();
    daemon
        .host(move |tx| {
            tx.sql
                .execute(
                    "UPDATE account_sources SET generation = generation + 1 WHERE account_id = ?1",
                    params![account],
                )
                .map(|_| ())
                .map_err(|_| issue(IssueCode::Unsupported))
        })
        .await
        .expect("host")
        .expect("rotate source");
    let command_b = submit_gated_switch(daemon, &child, &before).await;
    let card_b = daemon.read({
        let child = child.clone();
        let card_a = card_a.clone();
        move |state| {
            state
                .rows::<v1::OwnerRequest>()
                .values()
                .find(|r| {
                    r.source_id == child && r.resolution.is_none() && ref_id(&r.r#ref) != card_a
                })
                .map(|r| ref_id(&r.r#ref))
                .expect("card B")
        }
    });
    let receipt_a = stored_receipt(daemon, &command_a).await;
    assert_eq!(rejected_with(&receipt_a), Some(IssueCode::RevisionConflict));
    (child, before, command_a, card_a, command_b, card_b)
}

#[tokio::test]
async fn f571_denying_a_superseded_card_applies_the_approved_parked_switch() {
    let (daemon, dir) = seeded_daemon("f571-superseded-card");
    let (child, before, _, card_a, command_b, card_b) =
        park_switch_twice_across_rotation(&daemon).await;
    decide_card(&daemon, &card_b, true).await;
    let parked = daemon.read(|s| s.internal.agents[&child].pending_route.clone());
    assert_eq!(
        parked.map(|pending| pending.command_id),
        Some(command_b.clone()),
        "card A still blocks resumption"
    );
    decide_card(&daemon, &card_a, false).await;
    let (agent, meta, pin) = daemon.read(|s| {
        (
            s.get::<v1::Agent>(&child).cloned().expect("agent"),
            s.internal.agents.get(&child).cloned().expect("meta"),
            s.get::<v1::Pin>(&child).cloned().expect("pin"),
        )
    });
    let receipt = stored_receipt(&daemon, &command_b).await;
    assert_eq!(phase(&receipt), Some(v1::ReceiptPhase::Completed));
    assert_eq!(
        pin.route.as_ref().map(|r| r.model_key.as_str()),
        Some("claude-sonnet")
    );
    assert_eq!(receipt.revision, pin.generation);
    assert!(pin.generation > before.generation);
    assert!(meta.pending_route.is_none());
    let restart = daemon
        .host({
            let child = child.clone();
            move |tx| crate::handoff::restart_open(tx, &child)
        })
        .await
        .expect("host")
        .expect("restart");
    assert!(
        restart,
        "a same-session model switch enqueues its restart turn"
    );
    assert_eq!(agent_state(&agent), Some(AgentState::Running));
    assert!(!meta.turn_settled);
    daemon.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn f571_an_approved_switch_whose_endpoint_moved_again_settles_as_a_revision_conflict() {
    let (daemon, dir) = seeded_daemon("f571-moved-after-approval");
    let (child, before, _, card_a, command_b, card_b) =
        park_switch_twice_across_rotation(&daemon).await;
    decide_card(&daemon, &card_b, true).await;
    let matches =
        repark_card_as_local_v1(&daemon, &child, &card_b, Some("https://gpu-c.internal/v1")).await;
    assert_eq!(
        matches,
        (false, true),
        "card B no longer binds the live endpoint"
    );
    decide_card(&daemon, &card_a, false).await;
    let (agent, meta, pin) = daemon.read(|s| {
        (
            s.get::<v1::Agent>(&child).cloned().expect("agent"),
            s.internal.agents.get(&child).cloned().expect("meta"),
            s.get::<v1::Pin>(&child).cloned().expect("pin"),
        )
    });
    assert_eq!(pin, before, "a stale approval never installs");
    assert!(meta.pending_route.is_none(), "the switch is never stranded");
    let receipt = stored_receipt(&daemon, &command_b).await;
    assert_eq!(rejected_with(&receipt), Some(IssueCode::RevisionConflict));
    assert_eq!(agent_state(&agent), Some(AgentState::Waiting));
    daemon.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn f572_generic_answer_request_never_installs_an_unapproved_parked_switch() {
    let (daemon, dir) = seeded_daemon("f572-answer-request-pending");
    let (child, before, _, card_a, command_b, card_b) =
        park_switch_twice_across_rotation(&daemon).await;
    let answer_receipt = daemon
        .submit(
            &crate::daemon::Actor::owner(),
            v1::AnswerRequestRequest {
                meta: Some(v1::CommandMeta {
                    client_request_id: uuid::Uuid::now_v7().to_string(),
                    device_id: "desktop-local".into(),
                    target: Some(v1::Target {
                        environment_id: ids::ENV_LOCAL.into(),
                        mission_id: Some(ids::MISSION_LIVE.into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                request_id: card_b.clone(),
                answer: Some(v1::RequestAnswer {
                    answer: Some(v1::request_answer::Answer::Approval(
                        v1::ApprovalDecision::AllowOnce as i32,
                    )),
                }),
            },
        )
        .await
        .expect("answer request");
    assert_eq!(rejected_with(&answer_receipt), Some(IssueCode::GateBlocked));
    // Card B still blocks after obsolete card A is denied.
    decide_card(&daemon, &card_a, false).await;
    let (meta, pin) = daemon.read(|s| {
        (
            s.internal.agents.get(&child).cloned().expect("meta"),
            s.get::<v1::Pin>(&child).cloned().expect("pin"),
        )
    });
    assert_eq!(
        pin, before,
        "an unapproved ledger binding must never install a new pin"
    );
    assert_eq!(
        meta.pending_route.map(|p| p.command_id),
        Some(command_b.clone()),
        "parked switch remains unapplied while ledger binding is still pending"
    );
    let receipt = stored_receipt(&daemon, &command_b).await;
    assert_eq!(
        phase(&receipt),
        Some(v1::ReceiptPhase::Accepted),
        "switch receipt must not complete without a ledger approval"
    );
    daemon.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}
