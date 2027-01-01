//! F33, F41: which route changes restart an agent, and which wait for an answer.

use akort_daemon_mission::mission::completion;

use super::parked_switch::{idle_beside_a_gated_model, submit_gated_switch};
use super::queued_work::{owner_meta, reason, target_of};
use super::second_blocker::{ASK, answer, close, is_parked, open_question};
use super::start_gate::{host, turn_boundary};
use super::*;
use crate::daemon::Actor;

pub(super) const NEXT_MODEL: &str = "claude-sonnet";

pub(super) async fn on_opus(daemon: &AkortDaemon, turn_open: bool) -> String {
    put_implementer_primary(daemon, ids::MODEL_CLAUDE_OPUS).await;
    let agent = spawn_implementer(daemon, None).await;
    let id = agent.clone();
    host(daemon, move |tx| {
        let meta = tx.internal().agents.get_mut(&id).expect("meta");
        meta.turn_settled = !turn_open;
        meta.turn_generation = meta.turn_generation.max(1);
        let state = match turn_open {
            true => AgentState::Running,
            false => AgentState::Waiting,
        };
        akort_daemon_mission::mission::set_agent_state(tx, &id, state).map(drop)
    })
    .await;
    agent
}

/// A model change on the same account, which needs a restart.
pub(super) async fn change_model(
    daemon: &AkortDaemon,
    agent: &str,
    timing: RouteApplyTiming,
) -> v1::Receipt {
    let pin = daemon.read(|s| s.get::<v1::Pin>(agent).cloned().expect("pin"));
    let request = v1::SetAgentRouteRequest {
        meta: owner_meta(target_of(daemon, agent), 0),
        agent_id: agent.to_owned(),
        target_route: Some(claude_route(NEXT_MODEL)),
        context_policy: Some(ContextPolicy::Keep as i32),
        apply_timing: Some(timing as i32),
        expected_generation: pin.generation,
        target_account_key: Some(pin.account_key),
    };
    let changed = daemon.submit(&Actor::owner(), request).await;
    changed.expect("set route")
}

pub(super) fn model(daemon: &AkortDaemon, agent: &str) -> String {
    daemon.read(|s| {
        let pin = s.get::<v1::Pin>(agent).expect("pin");
        pin.route.as_ref().expect("route").model_key.clone()
    })
}

async fn restarts(daemon: &AkortDaemon, agent: &str) -> i64 {
    let agent = agent.to_owned();
    let sql = "SELECT COUNT(*) FROM outbox WHERE kind = 'restart_agent' AND target_id = ?1";
    let count = daemon.query_ledger(move |conn| {
        conn.query_row(sql, [agent], |row| row.get(0))
            .map_err(Into::into)
    });
    count.await.expect("restarts")
}

/// F41.
#[tokio::test]
async fn a_route_change_that_restarts_waits_for_the_answer_and_then_lands() {
    let (daemon, dir) = seeded_daemon("route-behind-question");
    let agent = on_opus(&daemon, true).await;
    let pending = change_model(&daemon, &agent, RouteApplyTiming::NextTurn).await;
    assert_eq!(rejected_with(&pending), None, "{pending:?}");
    open_question(&daemon, &agent).await;
    turn_boundary(&daemon, &agent)
        .await
        .expect("the turn still ends");
    assert!(is_parked(&daemon, &agent));
    assert_eq!(model(&daemon, &agent), ids::MODEL_CLAUDE_OPUS);
    assert_eq!(restarts(&daemon, &agent).await, 0);

    answer(&daemon).await;
    assert!(!is_parked(&daemon, &agent));
    assert_eq!(model(&daemon, &agent), NEXT_MODEL);
    assert_eq!(restarts(&daemon, &agent).await, 1);
    close(daemon, &dir);
}

/// F41: a change at once has nothing to wait in, so the person is told what is in the way.
#[tokio::test]
async fn an_immediate_route_change_names_the_open_question() {
    let (daemon, dir) = seeded_daemon("route-names-question");
    let agent = on_opus(&daemon, false).await;
    open_question(&daemon, &agent).await;
    let refused = change_model(&daemon, &agent, RouteApplyTiming::Immediate).await;
    assert_eq!(rejected_with(&refused), Some(IssueCode::GateBlocked));
    assert!(reason(&refused).contains(ASK), "{refused:?}");
    assert_eq!(model(&daemon, &agent), ids::MODEL_CLAUDE_OPUS);
    assert_eq!(restarts(&daemon, &agent).await, 0);
    close(daemon, &dir);
}

/// A model card asks the owner for a route, not for an answer to the agent's turn.
#[tokio::test]
async fn an_undecided_model_card_does_not_refuse_a_restart() {
    let (daemon, dir) = seeded_daemon("restart-beside-card");
    let (agent, pin) = idle_beside_a_gated_model(&daemon).await;
    submit_gated_switch(&daemon, &agent, &pin).await;
    assert!(is_parked(&daemon, &agent));
    let restart = v1::RestartAgentRequest {
        meta: owner_meta(target_of(&daemon, &agent), 0),
        context_policy: Some(ContextPolicy::Keep as i32),
    };
    let restarted = daemon.submit(&Actor::owner(), restart).await;
    let restarted = restarted.expect("restart");
    assert_eq!(rejected_with(&restarted), None, "{restarted:?}");
    assert_eq!(restarts(&daemon, &agent).await, 1);
    close(daemon, &dir);
}

/// F33.
#[tokio::test]
async fn only_a_requested_route_change_restarts_a_failed_agent() {
    let (daemon, dir) = seeded_daemon("route-of-failed");
    let agent = on_opus(&daemon, false).await;
    let id = agent.clone();
    host(&daemon, move |tx| {
        let why = Some("it broke".to_owned());
        completion::finish(tx, &id, AgentState::Failed, why).map(drop)
    })
    .await;
    let state = || daemon.read(|s| s.get::<v1::Agent>(&agent).and_then(agent_state));

    let id = agent.clone();
    let own = daemon.host(move |tx| {
        let account = tx.get::<v1::Pin>(&id).expect("pin").account_key.clone();
        let route = claude_route(NEXT_MODEL);
        let kind = RouteEventKind::Rollover;
        install_pin(tx, &id, route, &account, kind, None, "test_rollover").map(drop)
    });
    let refusal = own
        .await
        .expect("host")
        .expect_err("the daemon's own change");
    assert_eq!(refusal.code(), Some(IssueCode::GateBlocked));
    assert_eq!(state(), Some(AgentState::Failed));
    assert_eq!(model(&daemon, &agent), ids::MODEL_CLAUDE_OPUS);

    let asked = change_model(&daemon, &agent, RouteApplyTiming::Immediate).await;
    assert_eq!(rejected_with(&asked), None, "{asked:?}");
    assert_eq!(state(), Some(AgentState::Running));
    assert_eq!(model(&daemon, &agent), NEXT_MODEL);
    assert_eq!(restarts(&daemon, &agent).await, 1);
    close(daemon, &dir);
}
