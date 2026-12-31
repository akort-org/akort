use akort_proto::v1;
use chrono::{TimeZone, Utc};

use super::*;
use crate::mission::{AgentOutboxPayload, OUTBOX_KIND_SEND, encode_intent};
use crate::state::{AgentMeta, DaemonState, SpawnRoute};
use crate::storage::run_detached;

/// Claims a pending Send twice, with a `spawn_route` and without; the agent is pinned, so nothing else holds it back.
#[test]
fn a_send_waits_while_the_spawn_route_is_undecided() {
    let now = Utc.timestamp_opt(0, 0).unwrap();
    run_detached(&mut DaemonState::default(), "env", now, |tx| {
        tx.put(v1::Agent {
            r#ref: Some(tx.make_ref("agents", "a1", 1)),
            thread_id: "t1".into(),
            state: Some(v1::AgentState::Waiting as i32),
            ..Default::default()
        });
        tx.put(v1::Pin {
            r#ref: Some(tx.make_ref("pins", "a1", 1)),
            agent_id: "a1".into(),
            generation: 1,
            account_key: "acct-1".into(),
            route: Some(v1::RouteTarget {
                harness_key: "codex".into(),
                ..Default::default()
            }),
            ..Default::default()
        });
        let meta = AgentMeta {
            turn_settled: true,
            spawn_route: Some(SpawnRoute::default()),
            ..Default::default()
        };
        tx.internal().agents.insert("a1".into(), meta);
        let send = AgentOutboxPayload::Send {
            agent_id: "a1".into(),
            thread_id: "t1".into(),
            turn_id: "turn-1".into(),
            turn_generation: 1,
            payload_text: "go".into(),
            command_id: "c1".into(),
            actor: String::new(),
            device_id: String::new(),
            target_bytes: Vec::new(),
            result_ref_bytes: Vec::new(),
            revision: 1,
        };
        let payload = encode_intent(tx, "a1", &send)?;
        tx.sql
            .execute(
                "INSERT INTO outbox (intent_key, kind, target_kind, target_id, payload, state, created_cursor)
                 VALUES ('send:1', ?1, 'agents', 'a1', ?2, 'pending', 0)",
                params![OUTBOX_KIND_SEND, payload],
            )
            .expect("outbox row");
        let state = |tx: &Tx| -> String {
            let sql = "SELECT state FROM outbox WHERE intent_key = 'send:1'";
            tx.sql.query_row(sql, [], |row| row.get(0)).expect("row")
        };

        let waits = claim_intent(tx, "send:1", true)?;
        assert!(matches!(
            waits,
            IntentClaim::Blocked(DispatchBlock::FenceMoved)
        ));
        assert_eq!(state(tx), "pending");

        tx.internal()
            .agents
            .get_mut("a1")
            .expect("meta")
            .spawn_route = None;
        let claimed = claim_intent(tx, "send:1", true)?;
        assert!(matches!(claimed, IntentClaim::Claimed(..)));
        assert_eq!(state(tx), "claimed");
        Ok(())
    })
    .expect("ledger")
    .expect("claims");
}
