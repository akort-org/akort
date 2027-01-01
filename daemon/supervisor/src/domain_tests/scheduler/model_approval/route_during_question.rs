//! F112: a next-turn route change waits for the end of an open turn, also while its agent waits for an answer.

use super::parked_switch::{idle_beside_a_gated_model, submit_gated_switch};
use super::queued_work::{owner_meta, target_of};
use super::restart_refusals::{NEXT_MODEL, change_model, model, on_opus};
use super::second_blocker::{answer, close, is_parked, open_question};
use super::start_gate::host;
use super::*;
use crate::daemon::Actor;

/// The turn an agent runs and the pin it started on, as its runtime will report its end.
struct OpenTurn {
    turn_id: String,
    turn_generation: u64,
    pin_generation: u64,
}

impl OpenTurn {
    fn of(daemon: &AkortDaemon, agent: &str) -> Self {
        let (turn_id, pin_generation) = daemon.active_turn(agent).expect("active turn");
        let turn_generation = daemon.active_turn_generation(agent).expect("generation");
        Self {
            turn_id,
            turn_generation,
            pin_generation,
        }
    }

    async fn end(&self, daemon: &AkortDaemon, agent: &str) {
        let (generation, pin) = (self.turn_generation, self.pin_generation);
        let ended = daemon.turn_boundary(agent, &self.turn_id, generation, pin);
        ended.await.expect("the turn's end is not stale");
    }
}

fn pin_generation(daemon: &AkortDaemon, agent: &str) -> u64 {
    daemon.read(|s| s.get::<v1::Pin>(agent).expect("pin").generation)
}

/// An agent in an open turn that waits in `state` for an answer, with a next-turn switch to `NEXT_MODEL` accepted.
async fn switch_during_question(
    daemon: &AkortDaemon,
    state: AgentState,
) -> (String, OpenTurn, v1::Receipt) {
    let agent = on_opus(daemon, true).await;
    let turn = OpenTurn::of(daemon, &agent);
    open_question(daemon, &agent).await;
    let id = agent.clone();
    host(daemon, move |tx| {
        akort_daemon_mission::mission::set_agent_state(tx, &id, state).map(drop)
    })
    .await;
    let asked = change_model(daemon, &agent, RouteApplyTiming::NextTurn).await;
    assert_eq!(
        phase(&asked),
        Some(v1::ReceiptPhase::Accepted),
        "{state:?}: {asked:?}"
    );
    assert!(is_parked(daemon, &agent), "{state:?}");
    assert_eq!(pin_generation(daemon, &agent), turn.pin_generation);
    (agent, turn, asked)
}

#[tokio::test]
async fn a_switch_asked_during_a_question_lands_at_the_end_of_the_answered_turn() {
    // A question to the owner leaves the asker in NeedsYou, one to its parent in Waiting.
    for state in [AgentState::NeedsYou, AgentState::Waiting] {
        let (daemon, dir) = seeded_daemon("switch-during-question");
        let (agent, turn, asked) = switch_during_question(&daemon, state).await;

        answer(&daemon).await;
        assert!(is_parked(&daemon, &agent), "{state:?}: the turn still runs");
        assert_eq!(pin_generation(&daemon, &agent), turn.pin_generation);

        turn.end(&daemon, &agent).await;
        assert!(!is_parked(&daemon, &agent), "{state:?}");
        assert_eq!(pin_generation(&daemon, &agent), turn.pin_generation + 1);
        assert_eq!(model(&daemon, &agent), NEXT_MODEL, "{state:?}");
        let settled = stored_receipt(&daemon, &asked.client_request_id).await;
        assert_eq!(phase(&settled), Some(v1::ReceiptPhase::Completed));
        close(daemon, &dir);
    }
}

#[tokio::test]
async fn a_turn_that_ends_before_the_answer_keeps_the_switch_until_the_answer() {
    let (daemon, dir) = seeded_daemon("switch-turn-ends-first");
    let (agent, turn, _) = switch_during_question(&daemon, AgentState::NeedsYou).await;

    turn.end(&daemon, &agent).await;
    assert!(is_parked(&daemon, &agent), "the question is still open");
    assert_eq!(pin_generation(&daemon, &agent), turn.pin_generation);

    answer(&daemon).await;
    assert!(!is_parked(&daemon, &agent));
    assert_eq!(pin_generation(&daemon, &agent), turn.pin_generation + 1);
    assert_eq!(model(&daemon, &agent), NEXT_MODEL);
    close(daemon, &dir);
}

#[tokio::test]
async fn an_idle_agent_behind_a_model_card_still_switches_at_once() {
    let (daemon, dir) = seeded_daemon("switch-idle-card");
    let (agent, pin) = idle_beside_a_gated_model(&daemon).await;
    let carded = submit_gated_switch(&daemon, &agent, &pin).await;
    let state = daemon.read(|s| s.get::<v1::Agent>(&agent).and_then(agent_state));
    assert_eq!(state, Some(AgentState::NeedsYou));

    let route = v1::RouteTarget {
        effort_key: Some("high".into()),
        ..claude_route(ids::MODEL_CLAUDE_OPUS)
    };
    let request = v1::SetAgentRouteRequest {
        meta: owner_meta(target_of(&daemon, &agent), 0),
        agent_id: agent.clone(),
        target_route: Some(route.clone()),
        context_policy: Some(ContextPolicy::Keep as i32),
        apply_timing: Some(RouteApplyTiming::NextTurn as i32),
        expected_generation: pin.generation,
        target_account_key: Some(pin.account_key.clone()),
    };
    let switched = daemon.submit(&Actor::owner(), request).await;
    let switched = switched.expect("set route");
    assert_eq!(
        phase(&switched),
        Some(v1::ReceiptPhase::Completed),
        "{switched:?}"
    );
    assert!(!is_parked(&daemon, &agent));
    assert_eq!(pin_generation(&daemon, &agent), pin.generation + 1);
    let installed = daemon.read(|s| s.get::<v1::Pin>(&agent).and_then(|pin| pin.route.clone()));
    assert_eq!(installed, Some(route));
    let replaced = stored_receipt(&daemon, &carded).await;
    assert_eq!(rejected_with(&replaced), Some(IssueCode::RevisionConflict));
    close(daemon, &dir);
}

#[tokio::test]
async fn an_agent_that_never_ran_a_turn_switches_at_once() {
    let (daemon, dir) = seeded_daemon("switch-no-turn");
    let agent = on_opus(&daemon, false).await;
    let before = pin_generation(&daemon, &agent);
    let id = agent.clone();
    host(&daemon, move |tx| {
        let meta = tx.internal().agents.get_mut(&id).expect("meta");
        (meta.turn_id, meta.turn_settled) = (String::new(), false);
        Ok(())
    })
    .await;
    let switched = change_model(&daemon, &agent, RouteApplyTiming::NextTurn).await;
    assert_eq!(
        phase(&switched),
        Some(v1::ReceiptPhase::Completed),
        "{switched:?}"
    );
    assert!(!is_parked(&daemon, &agent));
    assert_eq!(pin_generation(&daemon, &agent), before + 1);
    assert_eq!(model(&daemon, &agent), NEXT_MODEL);
    close(daemon, &dir);
}
