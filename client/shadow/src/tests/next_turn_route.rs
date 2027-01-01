//! F112: like the daemon, a next-turn switch waits for the open turn of an agent that has asked a question.

use super::*;
use crate::atlas::REQUEST_REFRESH;

const AGENT: &str = AGENT_LOCATION_STREAM;

fn meta(expected_revision: u64) -> Option<v1::CommandMeta> {
    Some(v1::CommandMeta {
        client_request_id: uuid::Uuid::now_v7().to_string(),
        target: Some(v1::Target {
            environment_id: ENV_LOCAL.to_owned(),
            mission_id: Some(MISSION_LIVE.to_owned()),
            entity_id: Some(AGENT.to_owned()),
            owner_epoch: 1,
            ..Default::default()
        }),
        expected_revision,
        device_id: crate::identity::DEFAULT_DESKTOP_DEVICE_ID.to_owned(),
    })
}

fn pin_generation(controls: &ShadowControls) -> u64 {
    controls.shared.world.lock().pins[AGENT].generation
}

/// The seeded agent waits for the answer to `REQUEST_REFRESH`, inside an open turn or after it.
fn asking(turn_settled: bool) -> (ShadowBackend, ShadowControls) {
    let (backend, controls) = ShadowBackend::atlas();
    {
        let mut world = controls.shared.world.lock();
        let rec = world.agents.get_mut(AGENT).expect("agent");
        assert_eq!(rec.agent.state, Some(v1::AgentState::NeedsYou as i32));
        rec.turn_settled = turn_settled;
    }
    (backend, controls)
}

async fn switch_next_turn(backend: &ShadowBackend, expected_generation: u64) -> v1::Receipt {
    let request = v1::SetAgentRouteRequest {
        meta: meta(0),
        agent_id: AGENT.to_owned(),
        target_route: Some(v1::RouteTarget {
            environment_id: ENV_LOCAL.to_owned(),
            harness_key: HARNESS_CODEX.to_owned(),
            model_key: MODEL_GPT5.to_owned(),
            pool_key: POOL_CODEX_ATLAS.to_owned(),
            effort_key: None,
            execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
        }),
        target_account_key: None,
        context_policy: Some(v1::ContextPolicy::Keep as i32),
        apply_timing: Some(v1::RouteApplyTiming::NextTurn as i32),
        expected_generation,
    };
    backend.set_agent_route(request).await.expect("set route")
}

#[tokio::test]
async fn a_switch_asked_during_a_question_lands_when_the_answered_turn_ends() {
    let (backend, controls) = asking(false);
    let before = pin_generation(&controls);
    let asked = switch_next_turn(&backend, before).await;
    assert_eq!(
        asked.phase,
        Some(v1::ReceiptPhase::Accepted as i32),
        "{asked:?}"
    );
    assert_eq!(pin_generation(&controls), before);

    let answer = v1::AnswerRequestRequest {
        meta: meta(1),
        request_id: REQUEST_REFRESH.to_owned(),
        answer: Some(v1::RequestAnswer {
            answer: Some(v1::request_answer::Answer::OptionKey("every-5s".to_owned())),
        }),
    };
    let answered = backend.answer_request(answer).await.expect("answer");
    assert_eq!(answered.issue, None);
    assert_eq!(pin_generation(&controls), before, "the turn still runs");

    let ended = ScenarioInput::TurnBoundary {
        agent_id: AGENT.to_owned(),
    };
    controls.inject(ended).await.expect("turn ends");
    assert_eq!(pin_generation(&controls), before + 1);
}

#[tokio::test]
async fn a_switch_of_an_idle_agent_that_waits_for_an_answer_lands_at_once() {
    let (backend, controls) = asking(true);
    let before = pin_generation(&controls);
    let switched = switch_next_turn(&backend, before).await;
    assert_eq!(
        switched.phase,
        Some(v1::ReceiptPhase::Completed as i32),
        "{switched:?}"
    );
    assert_eq!(pin_generation(&controls), before + 1);
}
