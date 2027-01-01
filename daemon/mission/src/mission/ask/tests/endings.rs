//! Unanswered questions, and requests whose asker or addressee ends.

use super::*;

fn put_request(tx: &mut Tx, id: &str, body: Body) {
    tx.put(v1::OwnerRequest {
        r#ref: Some(tx.make_ref("requests", id, 1)),
        source_id: WORKER.into(),
        blocking: true,
        body: Some(body),
        ..Default::default()
    });
}

fn nudges(tx: &Tx) -> i64 {
    tx.sql
        .query_row("SELECT COUNT(*) FROM stage_nudges", [], |row| row.get(0))
        .expect("nudges")
}

fn resolution(tx: &Tx, id: &str) -> Option<Answer> {
    let resolution = request(tx, id).resolution?;
    resolution.answer.and_then(|answer| answer.answer)
}

fn request_count(tx: &Tx) -> u64 {
    let mission = tx.get::<v1::Mission>(MISSION).expect("mission");
    mission.request_count
}

#[test]
fn an_ignored_question_brings_one_reminder_and_then_goes_up() {
    world(|tx| {
        let id = ask(tx);
        remind_unanswered(tx, LEAD).expect("not told yet");
        assert_eq!(told_keys(tx, LEAD), [format!("request:{id}:1")]);
        assert_eq!(nudges(tx), 0, "a turn that never saw the question");

        for (agent, routing, next) in [(LEAD, 1, Some(ROOT)), (ROOT, 2, None)] {
            deliver(tx, agent);
            remind_unanswered(tx, agent).expect("first turn");
            assert_eq!(asks(tx, &id).as_deref(), Some(agent));
            let reminder = format!("request_reminder:{id}:{routing}");
            assert_eq!(told_keys(tx, agent), std::slice::from_ref(&reminder));
            remind_unanswered(tx, agent).expect("reminder still unread");
            assert_eq!(told_keys(tx, agent), [reminder]);

            deliver(tx, agent);
            remind_unanswered(tx, agent).expect("second turn");
            assert_eq!(asks(tx, &id).as_deref(), next);
            assert_eq!(told_keys(tx, agent), Vec::<String>::new());
            assert_eq!(nudges(tx), routing);
        }
        assert_eq!(state(tx, WORKER), Some(AgentState::NeedsYou));
    });
}

#[test]
fn an_answered_question_brings_no_reminder() {
    world(|tx| {
        let id = ask(tx);
        answer(tx, &id, text("Tabs")).expect("answered");
        assert_eq!(told_keys(tx, LEAD), Vec::<String>::new(), "taken back");
        remind_unanswered(tx, LEAD).expect("nothing open");
        assert_eq!(told_keys(tx, LEAD), Vec::<String>::new());
        assert_eq!(nudges(tx), 0);
    });
}

#[test]
fn a_question_moves_on_when_its_addressee_stops_or_fails() {
    world(|tx| {
        let id = ask(tx);
        deliver(tx, LEAD);
        end(tx, LEAD, AgentState::Stopped);
        assert_eq!(asks(tx, &id).as_deref(), Some(ROOT));
        assert_eq!(told_keys(tx, ROOT), [format!("request:{id}:2")]);
        assert_eq!(state(tx, WORKER), Some(AgentState::Waiting));
        deliver(tx, ROOT);
        end(tx, ROOT, AgentState::Failed);
        assert_eq!(asks(tx, &id), None);
        assert_eq!(state(tx, WORKER), Some(AgentState::NeedsYou));
        assert!(
            request(tx, &id).resolution.is_none(),
            "still to be answered"
        );
        assert_eq!(request_count(tx), 1);
    });
}

#[test]
fn a_finished_addressee_keeps_its_question_and_a_stopping_asker_its_own() {
    world(|tx| {
        let id = ask(tx);
        end(tx, LEAD, AgentState::Done);
        assert_eq!(asks(tx, &id).as_deref(), Some(LEAD));
        let meta = tx.internal().agents.get_mut(WORKER).expect("meta");
        meta.explicit_stop = true;
        end(tx, LEAD, AgentState::Stopped);
        assert_eq!(asks(tx, &id).as_deref(), Some(LEAD));
        assert_eq!(told_keys(tx, ROOT), Vec::<String>::new());
        end(tx, WORKER, AgentState::Stopped);
        assert!(request(tx, &id).resolution.is_some());
        assert_eq!(request_count(tx), 0);
    });
}

#[test]
fn an_ending_agent_withdraws_everything_but_its_model_cards_and_stays_ended() {
    for ending in [AgentState::Stopped, AgentState::Failed] {
        world(|tx| {
            let id = ask(tx);
            let permission = v1::ApprovalBody {
                summary: "Run the build?".into(),
                provider_request_ref: Some("ask-1".into()),
                ..Default::default()
            };
            put_request(tx, "permission", Body::Approval(permission));
            put_request(tx, "card", Body::ModelApproval(Default::default()));
            end(tx, WORKER, ending);

            assert!(matches!(resolution(tx, &id), Some(Answer::CustomRef(_))));
            let denied = Answer::Approval(v1::ApprovalDecision::Deny as i32);
            assert_eq!(resolution(tx, "permission"), Some(denied));
            assert!(request(tx, "card").resolution.is_none());
            assert_eq!(request_count(tx), 1, "{ending:?}: the card alone");
            assert_eq!(told_keys(tx, LEAD), Vec::<String>::new(), "{ending:?}");

            let kept = told(tx, WORKER);
            assert_eq!(kept.len(), 1, "{ending:?}: {kept:?}");
            assert_eq!(kept[0].0, format!("requests_withdrawn:{id}"));
            assert!(kept[0].1.contains("Tabs or spaces?"), "{kept:?}");
            assert!(!kept[0].1.contains("Run the build?"), "{kept:?}");
            assert_eq!(state(tx, WORKER), Some(ending));
            assert!(!woken(tx, WORKER), "{ending:?}");
        });
    }
}

#[test]
fn withdrawing_never_reopens_a_finished_agent() {
    world(|tx| {
        let id = ask(tx);
        end(tx, WORKER, AgentState::Done);
        assert!(request(tx, &id).resolution.is_some());
        assert_eq!(state(tx, WORKER), Some(AgentState::Done));
        assert_eq!(told_keys(tx, WORKER), Vec::<String>::new());
        assert!(!woken(tx, WORKER));
    });
}
