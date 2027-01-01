use akort_daemon_kernel::staging::{digest, stage_batch};
use chrono::{TimeZone, Utc};

use super::*;
use crate::mission::waves;
use crate::state::{AgentMeta, DaemonState, MissionMeta};
use crate::storage::run_detached;

const AGENT: &str = "a1";
const ITEM: &str = "q1";

/// An idle pinned agent whose queue has one item, `held` or claimed.
fn with_item(held: bool, claimed: bool, body: impl FnOnce(&mut Tx)) {
    let now = Utc.timestamp_opt(0, 0).unwrap();
    run_detached(&mut DaemonState::default(), "env", now, |tx| {
        tx.internal()
            .missions
            .insert("m1".into(), MissionMeta::default());
        tx.put(v1::Mission {
            r#ref: Some(tx.make_ref("missions", "m1", 1)),
            root_id: AGENT.into(),
            pause_phase: Some(v1::PausePhase::Live as i32),
            ..Default::default()
        });
        tx.put(v1::Agent {
            r#ref: Some(tx.make_ref("agents", AGENT, 1)),
            thread_id: "thread-1".into(),
            state: Some(AgentState::Waiting as i32),
            ..Default::default()
        });
        let meta = AgentMeta {
            mission_id: "m1".into(),
            turn_settled: true,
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
        let message_ref = stage(tx, "b0", b"first")?.result;
        tx.internal()
            .queued_send_meta
            .insert(ITEM.into(), QueuedSendMeta::default());
        tx.put(v1::QueueItem {
            r#ref: Some(tx.make_ref("queue", ITEM, 1)),
            thread_id: "thread-1".into(),
            message_ref,
            held,
            claim_id: claimed.then(|| "send:other".to_owned()),
            ..Default::default()
        });
        body(tx);
        Ok(())
    })
    .expect("ledger")
    .expect("seed");
}

/// Without this the message that brings the agent back is refused because of what already waits.
#[test]
fn a_plain_message_to_a_failed_agent_joins_its_queue() {
    with_item(false, false, |tx| {
        let mut agent = tx.get::<v1::Agent>(AGENT).cloned().expect("agent");
        agent.state = Some(AgentState::Failed as i32);
        tx.put(agent);
        let sent = plain_send(tx).expect("accepted").result.expect("item").id;
        assert_eq!(tx.rows::<v1::QueueItem>().len(), 2);
        let first = tx.get::<v1::QueueItem>(ITEM).expect("first");
        assert!(first.claim_id.is_some(), "what waited goes first");
        let next = tx.get::<v1::QueueItem>(&sent).expect("next");
        assert!(next.claim_id.is_none() && !next.held);
        assert!(send_staged(tx));
        let agent = tx.get::<v1::Agent>(AGENT).expect("agent");
        assert_ne!(agent_state(agent), Some(AgentState::Failed));
    });
}

fn send_staged(tx: &Tx) -> bool {
    tx.has_staged_outbox_for(("agents", AGENT), &[OUTBOX_KIND_SEND])
}

fn command() -> Option<v1::CommandMeta> {
    let target = v1::Target {
        environment_id: "env".into(),
        mission_id: Some("m1".into()),
        thread_id: Some("thread-1".into()),
        entity_id: Some(AGENT.into()),
        ..Default::default()
    };
    Some(v1::CommandMeta {
        target: Some(target),
        ..Default::default()
    })
}

fn stage(tx: &mut Tx, batch_id: &str, body: &[u8]) -> Decision {
    stage_batch(
        tx,
        &v1::StageBatchRequest {
            meta: command(),
            batch_id: batch_id.into(),
            purpose: Some(v1::StagePurpose::MessageBody as i32),
            ordinal: 0,
            digest: digest(body),
            chunk: body.to_vec(),
            final_chunk: true,
        },
    )
}

fn plain_send(tx: &mut Tx) -> Decision {
    let message_ref = stage(tx, "b1", b"go")?.result;
    let request = v1::SendRequest {
        meta: command(),
        message_ref,
        ..Default::default()
    };
    send(tx, &request)
}

#[test]
fn only_an_unheld_unclaimed_item_waits() {
    for (held, claimed, waits) in [
        (false, false, true),
        (true, false, false),
        (false, true, false),
        (true, true, false),
    ] {
        with_item(held, claimed, |tx| {
            assert_eq!(has_waiting_items(tx, AGENT), waits, "{held} {claimed}");
            assert!(!has_waiting_items(tx, "unknown"));
        });
    }
}

/// T20: the held item stays for its owner while everything else goes on.
#[test]
fn a_held_item_blocks_neither_a_wake_nor_a_message() {
    with_item(true, false, |tx| {
        waves::enqueue_system_wake(tx, AGENT, "k", "wave result".into(), None).expect("wake");
        assert!(send_staged(tx), "the wake is sent");
        assert!(tx.get::<v1::QueueItem>(ITEM).expect("item").held);
    });
    with_item(true, false, |tx| {
        plain_send(tx).expect("accepted");
        assert!(send_staged(tx), "the message is sent");
        assert!(tx.get::<v1::QueueItem>(ITEM).expect("item").held);
    });
    with_item(false, false, |tx| {
        let refused = plain_send(tx).expect_err("an unheld item goes first");
        assert_eq!(refused.code(), Some(IssueCode::GateBlocked));
    });
}
