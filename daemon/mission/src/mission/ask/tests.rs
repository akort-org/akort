//! Questions to a parent: who is asked, how it hears of it, and what an ending agent leaves behind.

mod answers;
mod endings;

use chrono::{TimeZone, Utc};

use super::*;
use crate::mission::requests::answer_request;
use crate::mission::{OUTBOX_KIND_SEND, completion};
use crate::state::{AgentMeta, MissionMeta};
use crate::storage::run_detached;

const ROOT: &str = "root";
const LEAD: &str = "lead";
const WORKER: &str = "worker";
const MISSION: &str = "m1";
const BEARER: &str = "akort-agent:0198b1c0-7d1e-7000-8000-000000000001";

/// A live mission with idle agents: `ROOT` over `LEAD` over `WORKER`.
fn seed(tx: &mut Tx) {
    let missions = &mut tx.internal().missions;
    missions.insert(MISSION.into(), MissionMeta::default());
    tx.put(v1::Mission {
        r#ref: Some(tx.make_ref("missions", MISSION, 1)),
        root_id: ROOT.into(),
        pause_phase: Some(v1::PausePhase::Live as i32),
        ..Default::default()
    });
    let tree = [
        (ROOT, None, "coordinator"),
        (LEAD, Some(ROOT), "lead"),
        (WORKER, Some(LEAD), "implementer"),
    ];
    for (id, parent, role) in tree {
        tx.put(v1::Agent {
            r#ref: Some(tx.make_ref("agents", id, 1)),
            parent_id: parent.map(str::to_owned),
            thread_id: format!("thread-{id}"),
            title: format!("The {id}"),
            role_key: role.into(),
            state: Some(AgentState::Waiting as i32),
            ..Default::default()
        });
        let meta = AgentMeta {
            mission_id: MISSION.into(),
            turn_settled: true,
            ..Default::default()
        };
        tx.internal().agents.insert(id.into(), meta);
    }
}

fn world(body: impl FnOnce(&mut Tx)) {
    let now = Utc.timestamp_opt(1_800_000_000, 0).unwrap();
    run_detached(&mut DaemonState::default(), "env", now, |tx| {
        seed(tx);
        body(tx);
        Ok(())
    })
    .expect("ledger")
    .expect("seed");
}

fn ask_as(tx: &mut Tx, agent: &'static str, question: &str) -> Decision {
    let before = std::mem::replace(&mut tx.actor, agent);
    let asked = ask_parent(
        tx,
        &v1::AskParentRequest {
            question: question.to_owned(),
            ..Default::default()
        },
    );
    tx.actor = before;
    asked
}

/// The worker's question; returns its request id.
fn ask(tx: &mut Tx) -> String {
    let asked = ask_as(tx, WORKER, "Tabs or spaces?").expect("asked");
    ref_id(&asked.result)
}

fn answer(tx: &mut Tx, request_id: &str, answer: Answer) -> Decision {
    let request = v1::AnswerRequestRequest {
        meta: Some(v1::CommandMeta::default()),
        request_id: request_id.to_owned(),
        answer: Some(v1::RequestAnswer {
            answer: Some(answer),
        }),
    };
    answer_request(tx, &request)
}

fn text(text: &str) -> Answer {
    Answer::CustomRef(v1::Ref {
        kind: "custom_answer".into(),
        id: text.into(),
        ..Default::default()
    })
}

fn request(tx: &Tx, id: &str) -> v1::OwnerRequest {
    tx.get::<v1::OwnerRequest>(id).cloned().expect("request")
}

/// The agent the request is addressed to; `None` is the Owner.
fn asks(tx: &Tx, id: &str) -> Option<String> {
    match addressee_of(&request(tx, id)) {
        Addressee::Agent(agent) => Some(agent),
        Addressee::Owner => None,
    }
}

/// The inbox entries of `agent` about requests, as `(key, text)`.
fn told(tx: &Tx, agent: &str) -> Vec<(String, String)> {
    let inbox = &tx.internal_ref().agents[agent].system_inbox;
    inbox
        .iter()
        .filter(|wake| wake.key.starts_with("request"))
        .map(|wake| (wake.key.clone(), wake.text.clone()))
        .collect()
}

fn told_keys(tx: &Tx, agent: &str) -> Vec<String> {
    told(tx, agent).into_iter().map(|(key, _)| key).collect()
}

/// A turn of `agent` carried its whole inbox.
fn deliver(tx: &mut Tx, agent: &str) {
    let meta = tx.internal().agents.get_mut(agent).expect("meta");
    meta.system_inbox.clear();
}

fn state(tx: &Tx, agent: &str) -> Option<AgentState> {
    tx.get::<v1::Agent>(agent).and_then(agent_state)
}

fn woken(tx: &Tx, agent: &str) -> bool {
    tx.has_staged_outbox_for(("agents", agent), &[OUTBOX_KIND_SEND])
}

fn end(tx: &mut Tx, agent: &str, state: AgentState) {
    if state == AgentState::Stopped {
        let meta = tx.internal().agents.get_mut(agent).expect("meta");
        meta.explicit_stop = true;
    }
    completion::finish(tx, agent, state, None).expect("finished");
    refresh_mission(tx, MISSION);
}

#[test]
fn a_question_wakes_a_parent_that_waits_for_its_wave_and_the_answer_text_comes_back() {
    world(|tx| {
        let mut worker = tx.get::<v1::Agent>(WORKER).cloned().expect("worker");
        worker.wave_id = Some("wave".into());
        tx.put(worker);
        tx.put(v1::Wave {
            r#ref: Some(tx.make_ref("waves", "wave", 1)),
            parent_id: LEAD.into(),
            generation: 1,
            required_count: 1,
            sealed: true,
            ..Default::default()
        });
        let id = ask(tx);
        assert_eq!(asks(tx, &id).as_deref(), Some(LEAD));
        assert_eq!(state(tx, WORKER), Some(AgentState::Waiting));
        let notices = told(tx, LEAD);
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].0, format!("request:{id}:1"));
        assert!(notices[0].1.contains("Tabs or spaces?"), "{notices:?}");
        let call = format!(r#"akort.ask_parent(action="answer", request_id="{id}""#);
        assert!(notices[0].1.contains(&call), "{notices:?}");
        assert!(
            woken(tx, LEAD),
            "an open wave does not hold a question back"
        );

        answer(tx, &id, text("Tabs, always")).expect("answered");
        let answers = told(tx, WORKER);
        assert_eq!(answers.len(), 1);
        assert_eq!(
            answers[0].1,
            format!("Your request {id} was answered: Tabs, always")
        );
        assert_eq!(state(tx, WORKER), Some(AgentState::Running));
        assert!(woken(tx, WORKER));
    });
}

#[test]
fn the_root_is_told_to_answer_with_its_own_tool() {
    world(|tx| {
        let asked = ask_as(tx, LEAD, "Which branch?").expect("asked");
        let id = ref_id(&asked.result);
        let call = format!(r#"akort.escalate(action="answer", request_id="{id}""#);
        assert!(told(tx, ROOT)[0].1.contains(&call));
    });
}

#[test]
fn a_question_goes_to_the_nearest_ancestor_that_can_answer() {
    use AgentState::{Done, Failed, Stopped, Waiting};
    type Ancestor = (AgentState, bool);
    let live: Ancestor = (Waiting, false);
    let table: [(Ancestor, Ancestor, Option<&str>); 7] = [
        (live, live, Some(LEAD)),
        ((Done, false), live, Some(LEAD)),
        ((Stopped, true), live, Some(ROOT)),
        ((Waiting, true), live, Some(ROOT)),
        ((Failed, false), live, Some(ROOT)),
        ((Failed, false), (Stopped, true), None),
        ((Waiting, true), (Failed, false), None),
    ];
    for (lead, root, expected) in table {
        world(|tx| {
            for (id, (to, stopping)) in [(LEAD, lead), (ROOT, root)] {
                if to != Waiting {
                    end(tx, id, to);
                }
                let meta = tx.internal().agents.get_mut(id).expect("meta");
                meta.explicit_stop = stopping;
            }
            let id = ask(tx);
            assert_eq!(asks(tx, &id).as_deref(), expected, "{lead:?} {root:?}");
            let waits = match expected {
                Some(_) => AgentState::Waiting,
                None => AgentState::NeedsYou,
            };
            assert_eq!(state(tx, WORKER), Some(waits), "{lead:?} {root:?}");
        });
    }
}

#[test]
fn escalating_takes_the_unread_question_along() {
    world(|tx| {
        let id = ask(tx);
        let raise = v1::EscalateRequest {
            request_id: id.clone(),
            ..Default::default()
        };
        escalate(tx, &raise).expect("to the root");
        assert_eq!(asks(tx, &id).as_deref(), Some(ROOT));
        assert_eq!(told_keys(tx, LEAD), Vec::<String>::new());
        assert_eq!(told_keys(tx, ROOT), [format!("request:{id}:2")]);
        escalate(tx, &raise).expect("to the owner");
        assert_eq!(asks(tx, &id), None);
        assert_eq!(told_keys(tx, ROOT), Vec::<String>::new());
        assert_eq!(state(tx, WORKER), Some(AgentState::NeedsYou));
        let top = escalate(tx, &raise).expect_err("nothing above the owner");
        assert_eq!(top.code(), Some(IssueCode::GateBlocked));
    });
}

#[test]
fn a_question_has_one_byte_to_eight_kib() {
    let table = [
        (String::new(), false),
        ("  \n".to_owned(), false),
        ("?".to_owned(), true),
        ("q".repeat(MAX_QUESTION_BYTES), true),
        ("q".repeat(MAX_QUESTION_BYTES + 1), false),
    ];
    for (question, taken) in table {
        world(|tx| {
            let asked = ask_as(tx, WORKER, &question);
            let size = question.len();
            match asked {
                Ok(_) => assert!(taken, "{size}"),
                Err(refused) => {
                    assert!(!taken, "{size}");
                    assert_eq!(refused.code(), Some(IssueCode::InvalidArgument), "{size}");
                    assert!(tx.rows::<v1::OwnerRequest>().is_empty(), "{size}");
                    assert_eq!(state(tx, WORKER), Some(AgentState::Waiting), "{size}");
                }
            }
        });
    }
}

#[test]
fn a_bearer_in_a_question_is_masked_everywhere() {
    world(|tx| {
        let asked = ask_as(tx, WORKER, &format!("Is {BEARER} right?")).expect("asked");
        let stored = request(tx, &ref_id(&asked.result));
        assert_eq!(super::asked(&stored), "Is [redacted] right?");
        let notice = &told(tx, LEAD)[0].1;
        assert!(notice.contains("Is [redacted] right?"), "{notice}");
        assert!(!notice.contains("0198b1c0"), "{notice}");
    });
}
