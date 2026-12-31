//! A route change without a card that a question holds back lands when the question closes.

use super::queued_work::{owner_meta, target_of};
use super::second_blocker::{answer, close, inbox, is_parked, open_question};
use super::start_gate::{host, turn_boundary};
use super::*;
use crate::daemon::Actor;

const NEXT_MODEL: &str = "claude-sonnet";

fn model(daemon: &AkortDaemon, agent: &str) -> String {
    daemon.read(|s| {
        let pin = s.get::<v1::Pin>(agent).expect("pin");
        pin.route.as_ref().expect("route").model_key.clone()
    })
}

/// An implementer whose turn is open, with a switch to `NEXT_MODEL` requested for its next one.
async fn switch_after_this_turn(daemon: &AkortDaemon) -> String {
    put_implementer_primary(daemon, ids::MODEL_CLAUDE_OPUS).await;
    let agent = spawn_implementer(daemon, None).await;
    let id = agent.clone();
    host(daemon, move |tx| {
        let meta = tx.internal().agents.get_mut(&id).expect("meta");
        meta.turn_settled = false;
        meta.turn_generation = meta.turn_generation.max(1);
        akort_daemon_mission::mission::set_agent_state(tx, &id, AgentState::Running).map(drop)
    })
    .await;
    let pin = daemon.read(|s| s.get::<v1::Pin>(&agent).cloned().expect("pin"));
    let switch = v1::SetAgentRouteRequest {
        meta: owner_meta(target_of(daemon, &agent), 0),
        agent_id: agent.clone(),
        target_route: Some(claude_route(NEXT_MODEL)),
        context_policy: Some(ContextPolicy::Keep as i32),
        apply_timing: Some(RouteApplyTiming::NextTurn as i32),
        expected_generation: pin.generation,
        target_account_key: Some(pin.account_key),
    };
    let accepted = daemon.submit(&Actor::owner(), switch).await;
    let accepted = accepted.expect("switch");
    assert_eq!(phase(&accepted), Some(v1::ReceiptPhase::Accepted));
    agent
}

#[tokio::test]
async fn a_requested_switch_lands_when_the_last_question_closes() {
    let (daemon, dir) = seeded_daemon("cardless-route");
    let agent = switch_after_this_turn(&daemon).await;
    open_question(&daemon, &agent).await;
    turn_boundary(&daemon, &agent).await.expect("turn ends");
    assert!(is_parked(&daemon, &agent), "the question is still open");
    assert_eq!(model(&daemon, &agent), ids::MODEL_CLAUDE_OPUS);

    answer(&daemon).await;
    assert!(!is_parked(&daemon, &agent));
    assert_eq!(model(&daemon, &agent), NEXT_MODEL);
    assert_eq!(inbox(&daemon, &agent), ["request_answer:second-blocker"]);
    close(daemon, &dir);
}
