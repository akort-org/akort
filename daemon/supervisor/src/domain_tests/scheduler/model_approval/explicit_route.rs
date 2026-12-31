//! A person's route choice: it replaces an undecided spawn route, and neither it nor a denial ever lands on a linked host.

use super::parked_switch::idle_beside_a_gated_model;
use super::queued_work::{owner_meta, park_on_card, reason};
use super::second_blocker::{close, is_parked};
use super::start_gate::{agent_target_of, host, idle_with_task};
use super::*;
use crate::daemon::Actor;
use crate::state::SpawnRoute;

const REFUSED: &str = "models on a linked host cannot be used yet";

fn on_linked_host(route: v1::RouteTarget) -> v1::RouteTarget {
    v1::RouteTarget {
        environment_id: ids::ENV_STUDIO.into(),
        execution_mode: Some(RouteExecutionMode::RemoteInferenceLocalExecution as i32),
        ..route
    }
}

async fn set_route(
    daemon: &AkortDaemon,
    agent: &str,
    route: v1::RouteTarget,
    account: &str,
    expected_generation: u64,
    timing: RouteApplyTiming,
) -> v1::Receipt {
    let request = v1::SetAgentRouteRequest {
        meta: owner_meta(agent_target_of(agent), 0),
        agent_id: agent.into(),
        target_route: Some(route),
        context_policy: Some(ContextPolicy::Keep as i32),
        apply_timing: Some(timing as i32),
        expected_generation,
        target_account_key: Some(account.into()),
    };
    let receipt = daemon.submit(&Actor::owner(), request).await;
    receipt.expect("set route")
}

fn pin_of(daemon: &AkortDaemon, agent: &str) -> Option<v1::Pin> {
    daemon.read(|state| state.get::<v1::Pin>(agent).cloned())
}

/// No reservation is held and none was ever asked for.
async fn assert_nothing_reserved(daemon: &AkortDaemon) {
    assert!(daemon.read(|state| state.internal.inference_reservations.is_empty()));
    let rows: i64 = daemon
        .query_ledger(|conn| {
            conn.query_row(
                "SELECT COUNT(*) FROM outbox WHERE kind = 'inference_slot_reserve'",
                [],
                |row| row.get(0),
            )
            .map_err(Into::into)
        })
        .await
        .expect("outbox");
    assert_eq!(rows, 0);
}

#[tokio::test]
async fn a_route_to_a_linked_host_is_refused_at_any_time_and_writes_nothing() {
    let (daemon, dir) = seeded_daemon("linked-host-route");
    let (agent, pin) = idle_beside_a_gated_model(&daemon).await;
    for timing in [RouteApplyTiming::Immediate, RouteApplyTiming::NextTurn] {
        let route = on_linked_host(claude_route(ids::MODEL_CLAUDE_OPUS));
        let account = &pin.account_key;
        let refused = set_route(&daemon, &agent, route, account, pin.generation, timing).await;
        assert_eq!(rejected_with(&refused), Some(IssueCode::GateBlocked));
        assert_eq!(reason(&refused), REFUSED, "{timing:?}");
        assert_eq!(pin_of(&daemon, &agent).as_ref(), Some(&pin));
        assert!(!is_parked(&daemon, &agent));
        assert_nothing_reserved(&daemon).await;
    }
    close(daemon, &dir);
}

#[tokio::test]
async fn an_explicit_route_ends_the_wait_for_a_spawn_route() {
    let (daemon, dir) = seeded_daemon("explicit-spawn-route");
    let (agent, pin) = idle_beside_a_gated_model(&daemon).await;
    let id = agent.clone();
    host(&daemon, move |tx| {
        tx.remove::<v1::Pin>(&id);
        let meta = tx.internal().agents.get_mut(&id).expect("meta");
        meta.spawn_route = Some(SpawnRoute::default());
        Ok(())
    })
    .await;
    let waits = |daemon: &AkortDaemon| {
        daemon.read(|state| state.internal.agents[&agent].spawn_route.is_some())
    };
    let next_turn = RouteApplyTiming::NextTurn;
    let route = claude_route(ids::MODEL_CLAUDE_OPUS);
    let linked = on_linked_host(route.clone());
    let refused = set_route(&daemon, &agent, linked, &pin.account_key, 0, next_turn).await;
    assert_eq!(rejected_with(&refused), Some(IssueCode::GateBlocked));
    assert!(waits(&daemon), "a refused choice decides nothing");

    let landed = set_route(
        &daemon,
        &agent,
        route.clone(),
        &pin.account_key,
        0,
        next_turn,
    )
    .await;
    assert_eq!(rejected_with(&landed), None, "{landed:?}");
    assert!(!waits(&daemon));
    let installed = pin_of(&daemon, &agent).expect("the chosen pin");
    assert_eq!(installed.route, Some(route));
    close(daemon, &dir);
}

/// Makes `route` the primary of every policy, so a denial falls back to it whatever policy the agent resolves to.
async fn primary_everywhere(daemon: &AkortDaemon, role: &'static str, route: v1::RouteTarget) {
    host(daemon, move |tx| {
        let mut policies: Vec<v1::FallbackPolicy> =
            tx.rows::<v1::FallbackPolicy>().values().cloned().collect();
        policies.push(v1::FallbackPolicy {
            r#ref: Some(tx.make_ref("policies", &format!("policy-{role}"), 1)),
            scope: Some(v1::fallback_policy::Scope::RoleKey(role.into())),
            ..Default::default()
        });
        for mut policy in policies {
            policy.primary = Some(route.clone());
            tx.put(policy);
        }
        Ok(())
    })
    .await;
}

/// The owner's denial is recorded, nothing stays parked, and no pin or reservation names a linked host.
async fn assert_denied(daemon: &AkortDaemon, agent: &str) {
    let denied = decide(daemon, agent, false).await;
    assert_eq!(rejected_with(&denied), None, "{denied:?}");
    assert!(!is_parked(daemon, agent));
    assert_nothing_reserved(daemon).await;
    let local = RouteExecutionMode::LocalExecution as i32;
    let pinned = pin_of(daemon, agent).and_then(|pin| pin.route);
    assert!(pinned.is_none_or(|route| route.execution_mode == Some(local)));
}

#[tokio::test]
async fn a_denial_without_a_pin_succeeds_although_the_primary_is_on_a_linked_host() {
    let (daemon, dir) = seeded_daemon("denied-linked-primary");
    put_implementer_primary(&daemon, SCARCE_MODEL).await;
    let agent = spawn_implementer(&daemon, None).await;
    assert_eq!(pin_of(&daemon, &agent), None);
    let linked = on_linked_host(claude_route(ids::MODEL_CLAUDE_OPUS));
    primary_everywhere(&daemon, "implementer", linked).await;
    assert_denied(&daemon, &agent).await;
    close(daemon, &dir);
}

#[tokio::test]
async fn a_denial_with_a_pin_succeeds_and_keeps_it_although_the_primary_is_on_a_linked_host() {
    let (daemon, dir) = seeded_daemon("denied-linked-primary-pinned");
    let agent = idle_with_task(&daemon).await;
    park_on_card(&daemon, &agent).await;
    let pin = pin_of(&daemon, &agent).expect("the reviewer's pin");
    let route = pin.route.clone().expect("route");
    let model = route.model_key.clone();
    host(&daemon, move |tx| {
        // Open again, so that only the linked host can refuse the primary.
        let now = tx.now.timestamp_millis();
        governance::put_policy(tx.sql, "reviewer", &model, false, None, now)
            .map(drop)
            .map_err(|_| issue(IssueCode::Unsupported))
    })
    .await;
    primary_everywhere(&daemon, "reviewer", on_linked_host(route)).await;
    assert_denied(&daemon, &agent).await;
    assert_eq!(pin_of(&daemon, &agent), Some(pin));
    close(daemon, &dir);
}
