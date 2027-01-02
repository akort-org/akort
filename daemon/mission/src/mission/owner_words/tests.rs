//! Which commands leave a row, and whose: every case runs the command itself.

use akort_daemon_kernel::staging::{STAGED_BATCH_KIND, digest, stage_batch};
use akort_proto::v1;
use akort_proto::v1::{AgentState, edit_queue_request::Edit, request_answer::Answer};
use chrono::{TimeZone, Utc};

use super::*;
use crate::error::DaemonError;
use crate::mission::requests::answer_request;
use crate::mission::{
    edit_queue, fail_dispatched, load_claimed_agent_outbox, park_spawn_task, send, steer,
};
use crate::state::{AgentMeta, DaemonState, MissionMeta};
use crate::storage::{Decision, run_detached};

const MISSION: &str = "m1";
const AGENT: &str = "a1";
const THREAD: &str = "thread-1";
const TURN: &str = "turn-1";
const BEARER: &str = "akort-agent:0198b1c0-7d1e-7000-8000-000000000001";

static OWNER: ActorKind = ActorKind::Owner;
static PHONE: ActorKind = ActorKind::Device;
static OTHER_AGENT: ActorKind = ActorKind::Agent {
    token_id: String::new(),
    agent_id: String::new(),
    role_key: String::new(),
    mission_id: String::new(),
    owner_epoch: 1,
    pin_generation: 1,
};
static BRIDGE: ActorKind = ActorKind::Bridge {
    token_id: String::new(),
    profile_id: String::new(),
};

/// A live mission with one agent, whose turn runs.
fn world(body: impl FnOnce(&mut Tx)) {
    let now = Utc.timestamp_opt(1_000, 0).unwrap();
    run_detached(&mut DaemonState::default(), "env", now, |tx| {
        let missions = &mut tx.internal().missions;
        missions.insert(MISSION.into(), MissionMeta::default());
        tx.put(v1::Mission {
            r#ref: Some(tx.make_ref("missions", MISSION, 1)),
            root_id: AGENT.into(),
            pause_phase: Some(v1::PausePhase::Live as i32),
            ..Default::default()
        });
        tx.put(v1::Agent {
            r#ref: Some(tx.make_ref("agents", AGENT, 1)),
            thread_id: THREAD.into(),
            state: Some(AgentState::Running as i32),
            ..Default::default()
        });
        let meta = AgentMeta {
            mission_id: MISSION.into(),
            turn_id: TURN.into(),
            ..Default::default()
        };
        tx.internal().agents.insert(AGENT.into(), meta);
        tx.put(v1::Pin {
            r#ref: Some(tx.make_ref("pins", AGENT, 1)),
            agent_id: AGENT.into(),
            account_key: "acct-1".into(),
            generation: 1,
            ..Default::default()
        });
        body(tx);
        Ok(())
    })
    .expect("ledger")
    .expect("seed");
}

fn target() -> v1::Target {
    v1::Target {
        environment_id: "env".into(),
        mission_id: Some(MISSION.into()),
        thread_id: Some(THREAD.into()),
        entity_id: Some(AGENT.into()),
        ..Default::default()
    }
}

fn meta() -> Option<v1::CommandMeta> {
    Some(v1::CommandMeta {
        target: Some(target()),
        ..Default::default()
    })
}

fn stage(tx: &mut Tx, batch_id: &str, text: &str) -> v1::Ref {
    let request = v1::StageBatchRequest {
        meta: meta(),
        batch_id: batch_id.into(),
        purpose: Some(v1::StagePurpose::MessageBody as i32),
        ordinal: 0,
        digest: digest(text.as_bytes()),
        chunk: text.as_bytes().to_vec(),
        final_chunk: true,
    };
    stage_batch(tx, &request).expect("staged");
    tx.make_ref(STAGED_BATCH_KIND, batch_id, 1)
}

fn send_as(
    tx: &mut Tx,
    sender: Option<&'static ActorKind>,
    mode: v1::SendDeliveryMode,
    batch_id: &str,
    text: &str,
) -> Decision {
    let message = stage(tx, batch_id, text);
    send_staged(tx, sender, mode, message)
}

fn send_staged(
    tx: &mut Tx,
    sender: Option<&'static ActorKind>,
    mode: v1::SendDeliveryMode,
    message: v1::Ref,
) -> Decision {
    tx.sender = sender;
    let request = v1::SendRequest {
        meta: meta(),
        message_ref: Some(message),
        delivery_mode: Some(mode as i32),
        ..Default::default()
    };
    send(tx, &request)
}

/// Queues `text` and answers the item's id.
fn queue(tx: &mut Tx, sender: Option<&'static ActorKind>, batch_id: &str, text: &str) -> String {
    let mode = v1::SendDeliveryMode::Queue;
    let queued = send_as(tx, sender, mode, batch_id, text).expect("queued");
    queued.result.expect("item").id
}

fn edit(tx: &mut Tx, sender: &'static ActorKind, item_id: &str, batch_id: &str, text: &str) {
    let message = stage(tx, batch_id, text);
    change(tx, sender, item_id, Edit::ReplaceMessageRef(message));
}

fn remove(tx: &mut Tx, sender: &'static ActorKind, item_id: &str) {
    change(tx, sender, item_id, Edit::Remove(v1::QueueRemove {}));
    assert!(tx.get::<v1::QueueItem>(item_id).is_none());
}

fn change(tx: &mut Tx, sender: &'static ActorKind, item_id: &str, edit: Edit) {
    tx.sender = Some(sender);
    let item = tx.get::<v1::QueueItem>(item_id).expect("item");
    let expected_revision = item.r#ref.as_ref().expect("ref").revision;
    let request = v1::EditQueueRequest {
        meta: Some(v1::CommandMeta {
            target: Some(v1::Target {
                entity_id: Some(item_id.into()),
                ..target()
            }),
            expected_revision,
            ..Default::default()
        }),
        item_id: item_id.into(),
        edit: Some(edit),
        ..Default::default()
    };
    edit_queue(tx, &request).expect("edited");
}

fn steer_as(tx: &mut Tx, sender: &'static ActorKind, request: v1::SteerRequest) -> Decision {
    tx.sender = Some(sender);
    steer(
        tx,
        &v1::SteerRequest {
            meta: meta(),
            method: Some(v1::SteerMethod::SendNow as i32),
            ..request
        },
    )
}

fn texts(tx: &Tx) -> Vec<String> {
    let mut stmt = tx
        .sql
        .prepare("SELECT body FROM asked_messages WHERE mission_id = ?1 ORDER BY rowid")
        .expect("prepare");
    let rows = stmt.query_map([MISSION], |row| row.get(0)).expect("query");
    rows.collect::<Result<_, _>>().expect("rows")
}

#[test]
fn only_the_owner_and_a_paired_device_leave_a_row() {
    for (sender, recorded) in [
        (Some(&OWNER), true),
        (Some(&PHONE), true),
        (Some(&OTHER_AGENT), false),
        (Some(&BRIDGE), false),
        (None, false),
    ] {
        world(|tx| {
            queue(tx, sender, "b1", "queue this text");
            let steered = v1::SendDeliveryMode::Steer;
            send_as(tx, sender, steered, "b2", "steer this text").expect("steered");
            let message_ref = Some(stage(tx, "b3", "into the running turn"));
            if let Some(sender) = sender {
                let request = v1::SteerRequest {
                    turn_id: TURN.into(),
                    message_ref,
                    ..Default::default()
                };
                steer_as(tx, sender, request).expect("steered");
            }
            let expected: &[&str] = match recorded {
                true => &[
                    "queue this text",
                    "steer this text",
                    "into the running turn",
                ],
                false => &[],
            };
            assert_eq!(texts(tx), expected, "{sender:?}");
        });
    }
}

#[test]
fn a_refused_message_leaves_no_row() {
    world(|tx| {
        let mut agent = tx.get::<v1::Agent>(AGENT).cloned().expect("agent");
        agent.state = Some(AgentState::Waiting as i32);
        tx.put(agent);
        let steered = v1::SendDeliveryMode::Steer;
        send_as(tx, Some(&OWNER), steered, "b1", "steer this text").expect_err("no turn runs");
        assert!(texts(tx).is_empty());
    });
}

#[test]
fn a_bearer_is_masked_before_it_is_stored() {
    world(|tx| {
        queue(tx, Some(&OWNER), "b1", &format!("use {BEARER} for it"));
        assert_eq!(texts(tx), ["use [redacted] for it"]);
    });
}

/// F266.
#[test]
fn the_same_text_sent_again_gets_no_second_row() {
    world(|tx| {
        queue(tx, Some(&OWNER), "b1", "build the login page");
        queue(tx, Some(&PHONE), "b2", "build the login page");
        assert_eq!(texts(tx).len(), 1);
        let item_id = find_quoted(tx.sql, MISSION, "build the login page").expect("unused");
        use_up(tx.sql, &item_id, "req-1").expect("used");
        queue(tx, Some(&OWNER), "b3", "build the login page");
        let again = find_quoted(tx.sql, MISSION, "build the login page");
        again.expect("said again after the first one was spent");
        queue(tx, Some(&OWNER), "b4", "build the login page!");
        assert_eq!(texts(tx).len(), 3, "only the exact text is the same");
    });
}

#[test]
fn the_same_message_sent_again_stays_spent() {
    world(|tx| {
        queue(tx, Some(&OWNER), "b1", "build the login page");
        let item_id = find_quoted(tx.sql, MISSION, "build the login page").expect("unused");
        use_up(tx.sql, &item_id, "req-1").expect("used");
        let message = tx.make_ref(STAGED_BATCH_KIND, "b1", 1);
        let queued = v1::SendDeliveryMode::Queue;
        send_staged(tx, Some(&OWNER), queued, message).expect("queued again");
        assert_eq!(texts(tx).len(), 1);
        let again = find_quoted(tx.sql, MISSION, "build the login page");
        assert!(matches!(again, Err(Refusal::AlreadyUsed)), "{again:?}");
    });
}

/// Claims the staged Send as the outbox worker does, then fails it.
fn fail_delivery(tx: &mut Tx) {
    tx.savepoint(|_| Ok::<_, DaemonError>(()))
        .expect("savepoint")
        .expect("flushed");
    tx.sql
        .execute(
            "UPDATE outbox SET state = 'claimed', claim_generation = 1 WHERE state = 'pending'",
            [],
        )
        .expect("claimed");
    let claimed = load_claimed_agent_outbox(tx).expect("outbox");
    let [intent] = claimed.as_slice() else {
        panic!("one Send is staged, not {}", claimed.len());
    };
    let failed = fail_dispatched(tx, intent.settlement(), "refused".into(), None);
    assert!(failed.expect("failed"));
}

#[test]
fn a_failed_delivery_that_is_sent_again_counts_once() {
    world(|tx| {
        let mut agent = tx.get::<v1::Agent>(AGENT).cloned().expect("agent");
        agent.state = Some(AgentState::Waiting as i32);
        tx.put(agent);
        let meta = tx.internal().agents.get_mut(AGENT).expect("meta");
        meta.turn_settled = true;
        let claimed = |tx: &Tx, item_id: &str| {
            let item = tx.get::<v1::QueueItem>(item_id).expect("item");
            item.claim_id.is_some()
        };
        let item = queue(tx, Some(&OWNER), "b1", "build the login page");
        assert!(claimed(tx, &item), "its delivery starts");
        fail_delivery(tx);
        assert!(!claimed(tx, &item), "it is back in the queue");
        change(tx, &OWNER, &item, Edit::SetHeld(false));
        assert!(claimed(tx, &item), "it is delivered again");
        assert_eq!(texts(tx).len(), 1);
        let row = find_quoted(tx.sql, MISSION, "build the login page").expect("unused");
        use_up(tx.sql, &row, "req-1").expect("used");
        let again = find_quoted(tx.sql, MISSION, "build the login page");
        assert!(matches!(again, Err(Refusal::AlreadyUsed)), "{again:?}");
    });
}

#[test]
fn the_row_follows_the_owners_own_edits() {
    world(|tx| {
        let item = queue(tx, Some(&OWNER), "b1", "build the login page");
        edit(tx, &PHONE, &item, "b2", "build the shop page");
        edit(tx, &OWNER, &item, "b3", "build the help page");
        assert_eq!(texts(tx), ["build the help page"]);
    });
}

/// F259.
#[test]
fn after_an_agents_edit_the_row_stays_as_it_was() {
    world(|tx| {
        let item = queue(tx, Some(&OWNER), "b1", "build the login page");
        edit(tx, &OTHER_AGENT, &item, "b2", "build a whole shop");
        assert_eq!(texts(tx), ["build the login page"]);
        edit(tx, &OWNER, &item, "b3", "build a whole shop now");
        assert_eq!(texts(tx), ["build the login page"]);
    });
}

#[test]
fn an_agents_text_is_not_the_owners_after_an_edit_or_send_now() {
    world(|tx| {
        let item = queue(tx, Some(&OTHER_AGENT), "b1", "build a whole shop");
        edit(tx, &OWNER, &item, "b2", "build a whole shop now");
        let request = v1::SteerRequest {
            turn_id: TURN.into(),
            promote_item_id: Some(item),
            ..Default::default()
        };
        steer_as(tx, &OWNER, request).expect("sent now");
        assert!(texts(tx).is_empty());
    });
}

#[test]
fn an_edit_to_a_text_with_its_own_row_keeps_one_row() {
    world(|tx| {
        queue(tx, Some(&OWNER), "b1", "build the login page");
        let item = queue(tx, Some(&OWNER), "b2", "build the shop page");
        edit(tx, &OWNER, &item, "b3", "build the login page");
        assert_eq!(texts(tx), ["build the login page"]);
    });
}

#[test]
fn a_message_the_owner_deletes_takes_its_unused_row_along() {
    world(|tx| {
        let item = queue(tx, Some(&OWNER), "b1", "build the login page");
        queue(tx, Some(&OWNER), "b2", "build the shop page");
        remove(tx, &PHONE, &item);
        assert_eq!(texts(tx), ["build the shop page"]);
    });
}

#[test]
fn a_used_row_stays_when_the_owner_deletes_the_message() {
    world(|tx| {
        let item = queue(tx, Some(&OWNER), "b1", "build the login page");
        let row = find_quoted(tx.sql, MISSION, "build the login page").expect("unused");
        use_up(tx.sql, &row, "req-1").expect("used");
        remove(tx, &OWNER, &item);
        assert_eq!(texts(tx), ["build the login page"]);
    });
}

#[test]
fn an_agent_that_deletes_the_owners_message_leaves_the_row() {
    world(|tx| {
        let item = queue(tx, Some(&OWNER), "b1", "build the login page");
        remove(tx, &OTHER_AGENT, &item);
        assert_eq!(texts(tx), ["build the login page"]);
    });
}

#[test]
fn an_edit_leaves_a_spent_row_as_it_was() {
    world(|tx| {
        let item = queue(tx, Some(&OWNER), "b1", "build the login page");
        let row = find_quoted(tx.sql, MISSION, "build the login page").expect("unused");
        use_up(tx.sql, &row, "req-1").expect("used");
        edit(tx, &OWNER, &item, "b2", "build the shop page");
        assert_eq!(texts(tx), ["build the login page", "build the shop page"]);
        find_quoted(tx.sql, MISSION, "build the shop page").expect("the new text counts");
    });
}

fn citation(id: &str, comment: &str) -> v1::MessageCitation {
    let quoted_text = "I could build a whole shop";
    v1::MessageCitation {
        id: id.into(),
        source_item_id: "transcript-1".into(),
        quoted_text: quoted_text.into(),
        comment: comment.into(),
        end_offset: quoted_text.len() as u32,
        ..Default::default()
    }
}

#[test]
fn comments_on_quoted_passages_are_the_owners_words_and_stay_with_the_message() {
    world(|tx| {
        let message_ref = Some(stage(tx, "b1", "about your plan"));
        tx.sender = Some(&OWNER);
        let request = v1::SendRequest {
            meta: meta(),
            message_ref,
            citations: vec![
                citation("c1", "only the login page"),
                citation("c2", ""),
                citation("c3", "no shop for now"),
            ],
            delivery_mode: Some(v1::SendDeliveryMode::Queue as i32),
            ..Default::default()
        };
        let item = send(tx, &request).expect("queued").result.expect("item").id;
        let comments = ["only the login page", "no shop for now"];
        assert_eq!(texts(tx), ["about your plan", comments[0], comments[1]]);
        let passage = find_quoted(tx.sql, MISSION, "build a whole shop");
        assert!(matches!(passage, Err(Refusal::NotFound)), "{passage:?}");

        edit(tx, &OWNER, &item, "b2", "about your new plan");
        assert_eq!(texts(tx), [comments[0], comments[1], "about your new plan"]);

        let spent = find_quoted(tx.sql, MISSION, comments[0]).expect("unused");
        use_up(tx.sql, &spent, "req-1").expect("used");
        remove(tx, &OWNER, &item);
        assert_eq!(texts(tx), [comments[0]], "only the spent row stays");
    });
}

#[test]
fn the_task_text_for_a_child_leaves_no_row() {
    world(|tx| {
        let task = stage(tx, "b1", "build the login page");
        tx.sender = Some(&OWNER);
        park_spawn_task(tx, &target(), task).expect("parked");
        assert_eq!(tx.rows::<v1::QueueItem>().len(), 1);
        assert!(texts(tx).is_empty());
    });
}

fn answer(tx: &mut Tx, sender: &'static ActorKind, request_id: &str, answer: Answer) {
    tx.put(v1::OwnerRequest {
        r#ref: Some(tx.make_ref("requests", request_id, 1)),
        source_id: AGENT.into(),
        body: Some(v1::owner_request::Body::Decision(v1::DecisionBody {
            question: "Which page?".into(),
            options: vec![v1::DecisionOption {
                option_key: "build a whole shop".into(),
                ..Default::default()
            }],
        })),
        ..Default::default()
    });
    tx.sender = Some(sender);
    let request = v1::AnswerRequestRequest {
        meta: meta(),
        request_id: request_id.into(),
        answer: Some(v1::RequestAnswer {
            answer: Some(answer),
        }),
    };
    answer_request(tx, &request).expect("answered");
}

#[test]
fn only_a_typed_answer_of_the_owner_leaves_a_row() {
    let typed = |text: &str| {
        Answer::CustomRef(v1::Ref {
            kind: "custom_answer".into(),
            id: text.into(),
            ..Default::default()
        })
    };
    world(|tx| {
        let option = Answer::OptionKey("build a whole shop".into());
        answer(tx, &OWNER, "r1", option);
        answer(tx, &OTHER_AGENT, "r2", typed("the agent answers this"));
        assert!(texts(tx).is_empty());
        answer(tx, &OWNER, "r3", typed("only the login page"));
        assert_eq!(texts(tx), ["only the login page"]);
        answer(tx, &PHONE, "r4", typed("and the help page"));
        assert_eq!(texts(tx), ["only the login page", "and the help page"]);
    });
}
