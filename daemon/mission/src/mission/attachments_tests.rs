//! Wave A T27 and Wave B T61 (text and attachments half): structured outbox attachments on Send and Steer.

use akort_daemon_kernel::staging::{digest, stage_batch};
use akort_proto::v1;
use akort_proto::v1::{AgentState, SendDeliveryMode, SteerMethod};
use akort_provider_types::launch::TurnAttempt;
use chrono::{TimeZone, Utc};
use rusqlite::params;

use super::delivery::start_queued_work;
use super::envelope::{ENVELOPE_ORIGIN, encode_intent, with_envelope};
use super::intents::{
    AgentDispatchAction, AgentOutboxPayload, CancelOutboxPayload, ClaimedAgentIntent,
};
use super::{
    IntentClaim, OUTBOX_KIND_SEND, OUTBOX_KIND_STEER, claim_intent, decode_outbox_payload,
    pending_agent_outbox, revalidate_for_dispatch, send, steer,
};
use crate::capacity::DEFAULT_ACCOUNT_CAPACITY;
use crate::error::DaemonError;
use crate::harness::ProviderSignal;
use crate::harness::session_store::{DispatchBlock, OutboxClaim, TurnFence};
use crate::scheduler::credential::credential_restored_in_tx;
use crate::scheduler::install_pin;
use crate::scheduler::outage_rejected_in_tx;
use crate::state::{
    AccountMeta, ActiveAttempt, AgentMeta, AttemptKey, AttemptKind, AttemptPhase, DaemonState,
    HoldReason, MissionMeta,
};
use crate::storage::{Tx, run_detached};

const AGENT: &str = "a1";
const THREAD: &str = "thread-1";
const ACCOUNT_1: &str = "acct-1";
const ACCOUNT_2: &str = "acct-2";

fn route() -> v1::RouteTarget {
    v1::RouteTarget {
        harness_key: "codex".into(),
        model_key: "gpt".into(),
        pool_key: "pool".into(),
        execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
        ..Default::default()
    }
}

fn add_account(tx: &mut Tx, id: &str, priority: i64) {
    tx.put(v1::Account {
        r#ref: Some(tx.make_ref("accounts", id, 1)),
        harness_key: "codex".into(),
        status: Some(v1::AccountLifecycleStatus::AccountStatusActive as i32),
        health: Some(v1::AccountHealth::Healthy as i32),
        ..Default::default()
    });
    tx.internal().accounts.insert(
        id.into(),
        AccountMeta {
            pool_key: "pool".into(),
            aimd_window: DEFAULT_ACCOUNT_CAPACITY,
            aimd_capacity: DEFAULT_ACCOUNT_CAPACITY,
            ..Default::default()
        },
    );
    tx.sql
        .execute(
            "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind, priority, enabled,
               refresh_owner, home_path, generation, created_at_ms, updated_at_ms)
             VALUES (?1, 'codex', ?1, 'local', ?2, 1, 'local_harness', '/home/x', 1, 0, 0)",
            params![id, priority],
        )
        .expect("account source");
}

fn with_pinned_agent(body: impl FnOnce(&mut Tx)) {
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
            thread_id: THREAD.into(),
            role_key: "implementer".into(),
            state: Some(AgentState::Waiting as i32),
            ..Default::default()
        });
        tx.internal().agents.insert(
            AGENT.into(),
            AgentMeta {
                mission_id: "m1".into(),
                turn_settled: true,
                ..Default::default()
            },
        );
        add_account(tx, ACCOUNT_1, 0);
        install_pin(
            tx,
            AGENT,
            route(),
            ACCOUNT_1,
            v1::RouteEventKind::Pinned,
            None,
            "test",
        )
        .expect("pin");
        body(tx);
        Ok(())
    })
    .expect("ledger")
    .expect("test");
}

fn flush(tx: &mut Tx) {
    tx.savepoint(|_| Ok::<_, DaemonError>(()))
        .expect("storage")
        .expect("flush");
}

fn put_two_artifacts(tx: &mut Tx) -> Vec<v1::Ref> {
    let specs = [
        ("art-1", "alpha.png", "image/png", 128u64, "a".repeat(64)),
        ("art-2", "beta.txt", "text/plain", 64u64, "b".repeat(64)),
    ];
    specs
        .into_iter()
        .map(|(id, name, media_type, size_bytes, sha256)| {
            let reference = tx.make_ref("artifacts", id, 1);
            tx.put(v1::Artifact {
                r#ref: Some(reference.clone()),
                media_type: media_type.into(),
                size_bytes,
                digest: format!("sha256:{sha256}"),
                source_revision: name.into(),
                ..Default::default()
            });
            reference
        })
        .collect()
}

fn target_meta() -> Option<v1::CommandMeta> {
    Some(v1::CommandMeta {
        target: Some(v1::Target {
            environment_id: "env".into(),
            mission_id: Some("m1".into()),
            thread_id: Some(THREAD.into()),
            entity_id: Some(AGENT.into()),
            ..Default::default()
        }),
        ..Default::default()
    })
}

fn stage_text(tx: &mut Tx, batch_id: &str, text: &str) -> v1::Ref {
    let bytes = text.as_bytes().to_vec();
    stage_batch(
        tx,
        &v1::StageBatchRequest {
            meta: target_meta(),
            batch_id: batch_id.into(),
            purpose: Some(v1::StagePurpose::MessageBody as i32),
            ordinal: 0,
            digest: digest(&bytes),
            chunk: bytes,
            final_chunk: true,
        },
    )
    .expect("stage")
    .result
    .expect("staged ref")
}

fn open_keys(tx: &mut Tx, kind: &str) -> Vec<String> {
    flush(tx);
    let mut stmt = tx
        .sql
        .prepare(
            "SELECT intent_key FROM outbox WHERE kind = ?1 AND target_id = ?2 AND state != 'done' ORDER BY created_cursor ASC, intent_key ASC",
        )
        .expect("sql");
    stmt.query_map([kind, AGENT], |row| row.get(0))
        .expect("rows")
        .collect::<Result<_, _>>()
        .expect("keys")
}

fn claim_one(
    tx: &mut Tx,
    key: &str,
) -> (
    Box<ClaimedAgentIntent>,
    crate::harness::session_store::DispatchAuthorization,
) {
    match claim_intent(tx, key, true).expect("claim") {
        IntentClaim::Claimed(intent, auth) => (intent, auth),
        _ => panic!("expected Claimed for {key}"),
    }
}

fn assert_two_files(attachments: &[v1::Attachment]) {
    assert_eq!(attachments.len(), 2, "{attachments:?}");
    assert_eq!(attachments[0].id, "art-1");
    assert_eq!(attachments[0].name, "alpha.png");
    assert_eq!(attachments[0].media_type, "image/png");
    assert_eq!(attachments[0].byte_size, 128);
    assert_eq!(attachments[1].id, "art-2");
    assert_eq!(attachments[1].name, "beta.txt");
    assert_eq!(attachments[1].media_type, "text/plain");
    assert_eq!(attachments[1].byte_size, 64);
}

#[test]
fn t27_direct_send_and_attachment_only_send_carry_two_files() {
    with_pinned_agent(|tx| {
        let refs = put_two_artifacts(tx);
        let msg = stage_text(tx, "b-direct", "inspect these");
        send(
            tx,
            &v1::SendRequest {
                meta: target_meta(),
                message_ref: Some(msg),
                attachment_refs: refs.clone(),
                ..Default::default()
            },
        )
        .expect("direct send");
        let keys = open_keys(tx, OUTBOX_KIND_SEND);
        assert_eq!(keys.len(), 1);
        let (claimed, _) = claim_one(tx, &keys[0]);
        assert!(
            matches!(&claimed.dispatch.action, AgentDispatchAction::Send { payload_text } if payload_text == "inspect these"),
            "{:?}",
            claimed.dispatch.action
        );
        assert_two_files(&claimed.dispatch.attachments);

        // Mark done and test an attachment-only message (empty text, two files).
        tx.sql
            .execute("UPDATE outbox SET state = 'done'", [])
            .expect("close");
        let empty = stage_text(tx, "b-empty", "");
        send(
            tx,
            &v1::SendRequest {
                meta: target_meta(),
                message_ref: Some(empty),
                attachment_refs: refs,
                ..Default::default()
            },
        )
        .expect("attachment-only send");
        let keys = open_keys(tx, OUTBOX_KIND_SEND);
        assert_eq!(keys.len(), 1);
        let (claimed, auth) = claim_one(tx, &keys[0]);
        let revalidated = revalidate_for_dispatch(tx, claimed, &auth)
            .expect("revalidate")
            .expect("still authorized")
            .expect("attachment-only send is never retired as empty");
        assert!(
            matches!(&revalidated.dispatch.action, AgentDispatchAction::Send { payload_text } if payload_text.is_empty()),
            "{:?}",
            revalidated.dispatch.action
        );
        assert_two_files(&revalidated.dispatch.attachments);
    });
}

#[test]
fn t27_queued_promoted_and_steered_sends_carry_two_files() {
    with_pinned_agent(|tx| {
        let refs = put_two_artifacts(tx);
        // Make agent busy so queued send stays queued until promoted.
        let mut agent = tx.get::<v1::Agent>(AGENT).expect("agent").clone();
        agent.state = Some(AgentState::Running as i32);
        tx.put(agent);
        let meta = tx.internal().agents.get_mut(AGENT).expect("meta");
        meta.turn_id = "turn-live".into();
        meta.turn_generation = 1;
        meta.turn_settled = false;

        // 1. Direct Steer with two files.
        let steer_msg = stage_text(tx, "b-steer", "pivot now");
        send(
            tx,
            &v1::SendRequest {
                meta: target_meta(),
                message_ref: Some(steer_msg),
                delivery_mode: Some(SendDeliveryMode::Steer as i32),
                attachment_refs: refs.clone(),
                ..Default::default()
            },
        )
        .expect("steer send");
        let steer_keys = open_keys(tx, OUTBOX_KIND_STEER);
        assert_eq!(steer_keys.len(), 1);
        let (claimed, _) = claim_one(tx, &steer_keys[0]);
        assert!(
            matches!(
                &claimed.dispatch.action,
                AgentDispatchAction::Steer {
                    method: SteerMethod::SendNow,
                    payload_text,
                    ..
                } if payload_text == "pivot now"
            ),
            "{:?}",
            claimed.dispatch.action
        );
        assert_two_files(&claimed.dispatch.attachments);
        tx.sql
            .execute("UPDATE outbox SET state = 'done'", [])
            .expect("close steer");

        // 2. Queued message with two files, promoted by `steer(promote_item_id)`.
        let q1_msg = stage_text(tx, "b-q1", "queued steer");
        let q1_ref = send(
            tx,
            &v1::SendRequest {
                meta: target_meta(),
                message_ref: Some(q1_msg),
                delivery_mode: Some(SendDeliveryMode::Queue as i32),
                attachment_refs: refs.clone(),
                ..Default::default()
            },
        )
        .expect("queue 1")
        .result
        .expect("queue ref");
        steer(
            tx,
            &v1::SteerRequest {
                meta: target_meta(),
                turn_id: "turn-live".into(),
                method: Some(SteerMethod::SendNow as i32),
                promote_item_id: Some(q1_ref.id.clone()),
                ..Default::default()
            },
        )
        .expect("promote via steer");
        let steer_keys = open_keys(tx, OUTBOX_KIND_STEER);
        assert_eq!(steer_keys.len(), 1);
        let (claimed, _) = claim_one(tx, &steer_keys[0]);
        assert!(
            matches!(
                &claimed.dispatch.action,
                AgentDispatchAction::Steer {
                    payload_text,
                    promoted_item_id: Some(id),
                    ..
                } if payload_text == "queued steer" && id == &q1_ref.id
            ),
            "{:?}",
            claimed.dispatch.action
        );
        assert_two_files(&claimed.dispatch.attachments);
        tx.sql
            .execute("UPDATE outbox SET state = 'done'", [])
            .expect("close steer 2");

        // 3. Queued message with two files, promoted as a normal Send once the turn settles.
        let q2_msg = stage_text(tx, "b-q2", "queued next turn");
        send(
            tx,
            &v1::SendRequest {
                meta: target_meta(),
                message_ref: Some(q2_msg),
                delivery_mode: Some(SendDeliveryMode::Queue as i32),
                attachment_refs: refs,
                ..Default::default()
            },
        )
        .expect("queue 2");
        let mut agent = tx.get::<v1::Agent>(AGENT).expect("agent").clone();
        agent.state = Some(AgentState::Waiting as i32);
        tx.put(agent);
        tx.internal()
            .agents
            .get_mut(AGENT)
            .expect("meta")
            .turn_settled = true;
        assert!(start_queued_work(tx, AGENT).expect("promote"));
        let send_keys = open_keys(tx, OUTBOX_KIND_SEND);
        assert_eq!(send_keys.len(), 1);
        let (claimed, _) = claim_one(tx, &send_keys[0]);
        assert!(
            matches!(&claimed.dispatch.action, AgentDispatchAction::Send { payload_text } if payload_text == "queued next turn"),
            "{:?}",
            claimed.dispatch.action
        );
        assert_two_files(&claimed.dispatch.attachments);
    });
}

#[test]
fn t27_corrupt_or_missing_attachments_refuses_message_and_never_sends_text_alone() {
    with_pinned_agent(|tx| {
        let origin = TurnFence {
            turn_gen: 0,
            pin_gen: 1,
        };
        // 1. Missing `attachments` field in JSON must not default to empty.
        let missing = serde_json::json!({
            "kind": "send",
            "origin": origin,
            "agent_id": AGENT,
            "thread_id": THREAD,
            "turn_id": "turn-1",
            "turn_generation": 1,
            "payload_text": "do not send alone",
            "command_id": "c-missing",
            "actor": "",
            "device_id": "",
            "target_bytes": [],
            "result_ref_bytes": [],
            "revision": 1,
        });
        let missing_bytes = serde_json::to_vec(&missing).expect("json");
        assert!(decode_outbox_payload("send:missing".into(), 1, &missing_bytes).is_err());

        // 2. Corrupt protobuf bytes in Send and Steer `attachments` refuse the message.
        let corrupt_send = AgentOutboxPayload::Send {
            agent_id: AGENT.into(),
            thread_id: THREAD.into(),
            turn_id: "turn-1".into(),
            turn_generation: 1,
            payload_text: "do not send alone".into(),
            attachments: vec![vec![0xff, 0xff, 0xff]],
            command_id: "c-corrupt".into(),
            actor: String::new(),
            device_id: String::new(),
            target_bytes: Vec::new(),
            result_ref_bytes: Vec::new(),
            revision: 1,
        };
        let corrupt_send_bytes = encode_intent(tx, AGENT, &corrupt_send).expect("encode");
        assert!(decode_outbox_payload("send:corrupt".into(), 1, &corrupt_send_bytes).is_err());

        let corrupt_steer = AgentOutboxPayload::Steer {
            agent_id: AGENT.into(),
            thread_id: THREAD.into(),
            turn_id: "turn-1".into(),
            turn_generation: 1,
            method: SteerMethod::SendNow as i32,
            payload_text: "do not steer alone".into(),
            attachments: vec![vec![0xff, 0xff, 0xff]],
            promoted_item_id: None,
            command_id: "c-corrupt-steer".into(),
            actor: String::new(),
            device_id: String::new(),
            target_bytes: Vec::new(),
            result_ref_bytes: Vec::new(),
            revision: 1,
        };
        let corrupt_steer_bytes = encode_intent(tx, AGENT, &corrupt_steer).expect("encode");
        assert!(decode_outbox_payload("steer:corrupt".into(), 1, &corrupt_steer_bytes).is_err());

        // Enqueue both bad rows and verify pending_agent_outbox holds them and never dispatches.
        tx.enqueue(
            "send:missing",
            OUTBOX_KIND_SEND,
            ("agents", AGENT),
            missing_bytes,
        );
        tx.enqueue(
            "send:corrupt",
            OUTBOX_KIND_SEND,
            ("agents", AGENT),
            corrupt_send_bytes,
        );
        flush(tx);
        let pending = pending_agent_outbox(tx).expect("pending");
        assert!(
            pending.is_empty(),
            "corrupt rows must never be dispatched: {pending:?}"
        );
        assert!(
            tx.internal_ref()
                .uncertain_outbox_intents
                .contains_key("send:missing")
        );
        assert!(
            tx.internal_ref()
                .uncertain_outbox_intents
                .contains_key("send:corrupt")
        );

        // 3. RestartAgent and CancelTurn decode with empty attachments.
        let restart = AgentOutboxPayload::RestartAgent {
            agent_id: AGENT.into(),
            thread_id: THREAD.into(),
            turn_id: "turn-r".into(),
            turn_generation: 1,
            context_policy: v1::ContextPolicy::Fresh as i32,
            command_id: "c-r".into(),
            actor: String::new(),
            device_id: String::new(),
            target_bytes: Vec::new(),
            result_ref_bytes: Vec::new(),
            revision: 1,
        };
        let restart_bytes = with_envelope(
            &serde_json::to_vec(&restart).expect("json"),
            ENVELOPE_ORIGIN,
            &origin,
        )
        .expect("envelope");
        let decoded_restart =
            decode_outbox_payload("restart:1".into(), 1, &restart_bytes).expect("restart");
        assert!(decoded_restart.dispatch.attachments.is_empty());

        let cancel = CancelOutboxPayload::CancelTurn {
            agent_id: AGENT.into(),
            attempt: ActiveAttempt {
                intent_key: "send:old".into(),
                turn_id: "turn-old".into(),
                turn_generation: 1,
                kind: AttemptKind::Send,
                key: AttemptKey::default(),
                session_gen: 1,
                session_bind_token: String::new(),
                pin_generation: 1,
                phase: AttemptPhase::Reserved,
            },
        };
        let cancel_bytes = serde_json::to_vec(&cancel).expect("json");
        let decoded_cancel =
            decode_outbox_payload("cancel:send:old".into(), 1, &cancel_bytes).expect("cancel");
        assert!(decoded_cancel.dispatch.attachments.is_empty());
    });
}

fn reserve_send(tx: &mut Tx, key: &str) -> (OutboxClaim, TurnAttempt, u64) {
    let (claimed, _) = claim_one(tx, key);
    let pin_generation = tx.get::<v1::Pin>(AGENT).expect("pin").generation;
    let claim = OutboxClaim {
        intent_key: key.to_owned(),
        claim_generation: claimed.dispatch.claim_generation,
    };
    let meta = tx.internal().agents.get_mut(AGENT).expect("meta");
    let attempt = TurnAttempt {
        intent_key: key.to_owned(),
        turn_id: claimed.dispatch.turn_id.clone(),
        turn_generation: claimed.dispatch.turn_generation,
    };
    meta.active_attempt = Some(ActiveAttempt {
        intent_key: attempt.intent_key.clone(),
        turn_id: attempt.turn_id.clone(),
        turn_generation: attempt.turn_generation,
        kind: AttemptKind::Send,
        key: AttemptKey::default(),
        session_gen: 1,
        session_bind_token: String::new(),
        pin_generation,
        phase: AttemptPhase::Reserved,
    });
    (claim, attempt, pin_generation)
}

fn login_rejected_signal() -> ProviderSignal {
    ProviderSignal {
        http_status: Some(401),
        credential_epoch: Some(1),
        ..Default::default()
    }
}

#[test]
fn t61_rejected_login_before_acceptance_keeps_text_and_attachments() {
    // 1. With a second account: rollover restamps the same Send with its text and attachments, no A1 wake.
    with_pinned_agent(|tx| {
        add_account(tx, ACCOUNT_2, 1);
        let refs = put_two_artifacts(tx);
        let msg = stage_text(tx, "b-t61-a", "ship with files");
        send(
            tx,
            &v1::SendRequest {
                meta: target_meta(),
                message_ref: Some(msg),
                attachment_refs: refs,
                ..Default::default()
            },
        )
        .expect("send");
        let keys = open_keys(tx, OUTBOX_KIND_SEND);
        assert_eq!(keys.len(), 1);
        let key = keys[0].clone();
        let (claim, attempt, pin_gen) = reserve_send(tx, &key);

        let rejected = outage_rejected_in_tx(
            tx,
            AGENT,
            &claim,
            &attempt,
            pin_gen,
            &login_rejected_signal(),
        )
        .expect("reject");
        assert!(rejected);
        assert_eq!(
            tx.get::<v1::Pin>(AGENT).expect("pin").account_key,
            ACCOUNT_2
        );
        assert!(tx.internal_ref().agents[AGENT].system_inbox.is_empty());
        assert_eq!(open_keys(tx, OUTBOX_KIND_SEND), std::slice::from_ref(&key));

        let (reclaimed, auth) = claim_one(tx, &key);
        let revalidated = revalidate_for_dispatch(tx, reclaimed, &auth)
            .expect("revalidate")
            .expect("authorized")
            .expect("ready");
        assert!(
            matches!(&revalidated.dispatch.action, AgentDispatchAction::Send { payload_text } if payload_text == "ship with files"),
            "{:?}",
            revalidated.dispatch.action
        );
        assert_two_files(&revalidated.dispatch.attachments);
    });

    // 2. Without a second account: credential hold, Send stays pending, then delivers once after sign-in.
    with_pinned_agent(|tx| {
        let refs = put_two_artifacts(tx);
        let msg = stage_text(tx, "b-t61-b", "wait for login");
        send(
            tx,
            &v1::SendRequest {
                meta: target_meta(),
                message_ref: Some(msg),
                attachment_refs: refs,
                ..Default::default()
            },
        )
        .expect("send");
        let keys = open_keys(tx, OUTBOX_KIND_SEND);
        assert_eq!(keys.len(), 1);
        let key = keys[0].clone();
        let (claim, attempt, pin_gen) = reserve_send(tx, &key);

        let rejected = outage_rejected_in_tx(
            tx,
            AGENT,
            &claim,
            &attempt,
            pin_gen,
            &login_rejected_signal(),
        )
        .expect("reject");
        assert!(rejected);
        assert_eq!(
            tx.internal_ref().agents[AGENT]
                .hold
                .as_ref()
                .map(|h| h.reason.clone()),
            Some(HoldReason::Credential {
                account: ACCOUNT_1.into()
            })
        );
        assert!(matches!(
            claim_intent(tx, &key, true).expect("claim"),
            IntentClaim::Blocked(DispatchBlock::RecoveryHold)
        ));

        assert!(
            crate::routing::accounts::confirm_credential(tx.sql, ACCOUNT_1, 1, 1)
                .expect("confirmed")
        );
        credential_restored_in_tx(tx, ACCOUNT_1).expect("restored");
        assert_eq!(open_keys(tx, OUTBOX_KIND_SEND), std::slice::from_ref(&key));
        let (reclaimed, auth) = claim_one(tx, &key);
        let revalidated = revalidate_for_dispatch(tx, reclaimed, &auth)
            .expect("revalidate")
            .expect("authorized")
            .expect("ready");
        assert!(
            matches!(
                &revalidated.dispatch.action,
                AgentDispatchAction::Send { payload_text } if payload_text.starts_with("wait for login")
            ),
            "{:?}",
            revalidated.dispatch.action
        );
        assert_two_files(&revalidated.dispatch.attachments);
    });
}
