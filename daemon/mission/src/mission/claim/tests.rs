use akort_proto::v1;
use chrono::{TimeZone, Utc};

use super::*;
use crate::mission::envelope::ENVELOPE_ORIGIN;
use crate::mission::intents::CancelOutboxPayload;
use crate::mission::{AgentOutboxPayload, OUTBOX_KIND_SEND, encode_intent};
use crate::state::{
    ActiveAttempt, AgentMeta, AttemptKey, AttemptKind, AttemptPhase, DaemonState, SpawnRoute,
};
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
            attachments: Vec::new(),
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

/// Every kind of intent against a folder that is not ready: only those that start a turn wait for it or fail with it.
#[test]
fn only_an_intent_that_starts_a_turn_waits_for_the_folder() {
    let attempt = ActiveAttempt {
        intent_key: "send:0".into(),
        turn_id: "turn-1".into(),
        turn_generation: 1,
        kind: AttemptKind::Send,
        key: AttemptKey::default(),
        session_gen: 1,
        session_bind_token: String::new(),
        pin_generation: 0,
        phase: AttemptPhase::Reserved,
    };
    let text = |kind: &str, method: Option<v1::SteerMethod>| {
        serde_json::json!({
            "kind": kind, "agent_id": "a1", "thread_id": "t1", "turn_id": "turn-1", "turn_generation": 0,
            "method": method.map(|method| method as i32), "payload_text": "go", "attachments": [], "promoted_item_id": null,
            "context_policy": 0, "command_id": "c1", "actor": "", "device_id": "", "target_bytes": [],
            "result_ref_bytes": [], "revision": 1,
        })
    };
    let cancel = CancelOutboxPayload::CancelTurn {
        agent_id: "a1".into(),
        attempt,
    };
    let cases = [
        ("send", text("send", None), true),
        ("restart", text("restart_agent", None), true),
        (
            "safe restart",
            text("steer", Some(v1::SteerMethod::SafeRestart)),
            true,
        ),
        (
            "send now",
            text("steer", Some(v1::SteerMethod::SendNow)),
            false,
        ),
        (
            "cancel",
            serde_json::to_value(&cancel).expect("cancel"),
            false,
        ),
    ];
    let now = Utc.timestamp_opt(0, 0).unwrap();
    for (name, payload, waits) in cases {
        for gate in [
            ClaimGate::Ready,
            ClaimGate::Blocked,
            ClaimGate::Failed {
                reason: "gone".into(),
            },
        ] {
            let claimed = run_detached(&mut DaemonState::default(), "env", now, |tx| {
                tx.put(v1::Agent {
                    r#ref: Some(tx.make_ref("agents", "a1", 1)),
                    state: Some(v1::AgentState::Running as i32),
                    ..Default::default()
                });
                tx.internal()
                    .agents
                    .insert("a1".into(), AgentMeta::default());
                let bytes = serde_json::to_vec(&payload).expect("payload");
                let bytes = with_envelope(&bytes, ENVELOPE_ORIGIN, &turn_fence(tx, "a1"))?;
                tx.sql
                    .execute(
                        "INSERT INTO outbox (intent_key, kind, target_kind, target_id, payload, state, created_cursor)
                         VALUES ('i1', 'any', 'agents', 'a1', ?1, 'pending', 0)",
                        params![bytes],
                    )
                    .expect("outbox row");
                let claim = claim_through(tx, "i1", true, |_, _| Ok(gate.clone()))?;
                let sql = "SELECT state FROM outbox WHERE intent_key = 'i1'";
                let row: String = tx.sql.query_row(sql, [], |row| row.get(0)).expect("row");
                Ok(match claim {
                    IntentClaim::Claimed(..) => (true, row),
                    IntentClaim::Blocked(DispatchBlock::FenceMoved) => (false, row),
                    IntentClaim::Stale => (false, row),
                    _ => panic!("{name} {gate:?}: not claimed, kept waiting or failed"),
                })
            })
            .expect("ledger")
            .expect("claim");
            let (runs, row) = match (&gate, waits) {
                (ClaimGate::Ready, _) | (_, false) => (true, "claimed"),
                (ClaimGate::Blocked, true) => (false, "pending"),
                (ClaimGate::Failed { .. }, true) => (false, "done"),
            };
            assert_eq!(claimed, (runs, row.to_owned()), "{name} {gate:?}");
        }
    }
}
