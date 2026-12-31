//! One agent pinned by `install_pin` to an account whose login the provider rejects, with real Sends and claims.

use akort_daemon_kernel::staging::{digest, stage_batch};
use akort_provider_types::launch::TurnAttempt;

use super::*;
use crate::capacity::DEFAULT_ACCOUNT_CAPACITY;
use crate::error::DaemonError;
use crate::harness::QuotaWindowKind;
use crate::harness::session_store::DispatchBlock;
use crate::mission::{IntentClaim, blockers, claim_intent};
use crate::scheduler::install_pin;
use crate::scheduler::outage::{outage_rejected_in_tx, outage_terminal_in_tx};
use crate::state::AccountMeta;

pub const SECOND: &str = "acct-2";
pub const THREAD: &str = "thread-1";

pub fn route() -> v1::RouteTarget {
    v1::RouteTarget {
        harness_key: "codex".into(),
        model_key: "gpt".into(),
        pool_key: "pool".into(),
        execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
        ..Default::default()
    }
}

pub fn login() -> ProviderSignal {
    ProviderSignal {
        http_status: Some(401),
        credential_epoch: Some(1),
        ..Default::default()
    }
}

pub fn quota() -> ProviderSignal {
    ProviderSignal {
        http_status: Some(429),
        quota_window: Some(QuotaWindowKind::FiveHour),
        resets_at: Utc.timestamp_opt(3_600, 0).single(),
        ..Default::default()
    }
}

/// An open account of `harness` in `pool`; a lower `priority` is picked first.
pub fn account(tx: &mut Tx, id: &str, priority: i64, harness: &str, pool: &str) {
    tx.put(v1::Account {
        r#ref: Some(tx.make_ref("accounts", id, 1)),
        harness_key: harness.into(),
        status: Some(v1::AccountLifecycleStatus::AccountStatusActive as i32),
        health: Some(v1::AccountHealth::Healthy as i32),
        ..Default::default()
    });
    let meta = AccountMeta {
        pool_key: pool.into(),
        aimd_window: DEFAULT_ACCOUNT_CAPACITY,
        aimd_capacity: DEFAULT_ACCOUNT_CAPACITY,
        ..Default::default()
    };
    tx.internal().accounts.insert(id.into(), meta);
    tx.sql
        .execute(
            "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind, priority, enabled,
               refresh_owner, home_path, generation, created_at_ms, updated_at_ms)
             VALUES (?1, ?2, ?1, 'local', ?3, 1, 'local_harness', '/home/x', 1, 0, 0)",
            params![id, harness, priority],
        )
        .expect("source");
}

pub fn second_account(tx: &mut Tx) {
    account(tx, SECOND, 1, "codex", "pool");
}

/// An idle, live agent with a role; it has no pin yet.
pub fn agent(tx: &mut Tx, id: &str, thread: &str) {
    tx.put(v1::Agent {
        r#ref: Some(tx.make_ref("agents", id, 1)),
        thread_id: thread.into(),
        role_key: "implementer".into(),
        state: Some(AgentState::Waiting as i32),
        ..Default::default()
    });
    let meta = AgentMeta {
        mission_id: "m1".into(),
        turn_settled: true,
        ..Default::default()
    };
    tx.internal().agents.insert(id.into(), meta);
}

pub fn pin_to(tx: &mut Tx, id: &str, route: v1::RouteTarget, account: &str) -> v1::Pin {
    let kind = v1::RouteEventKind::Pinned;
    install_pin(tx, id, route, account, kind, None, "test").expect("pin")
}

/// Runs `body` on the idle [`AGENT`], pinned to [`ACCOUNT`], the only account.
pub fn pinned(body: impl FnOnce(&mut Tx)) {
    held(AgentState::Waiting, None, |tx| {
        agent(tx, AGENT, THREAD);
        account(tx, ACCOUNT, 0, "codex", "pool");
        pin_to(tx, AGENT, route(), ACCOUNT);
        body(tx);
    });
}

/// Writes what this transaction staged, as the end of a savepoint does.
pub fn flush(tx: &mut Tx) {
    tx.savepoint(|_| Ok::<_, DaemonError>(()))
        .expect("storage")
        .expect("flushed");
}

/// Sends a message to the idle agent and returns the key of its pending Send.
pub fn send(tx: &mut Tx, id: &str, thread: &str) -> String {
    let body = format!("task of {id}").into_bytes();
    let meta = Some(v1::CommandMeta {
        target: Some(v1::Target {
            environment_id: "env".into(),
            mission_id: Some("m1".into()),
            thread_id: Some(thread.into()),
            entity_id: Some(id.into()),
            ..Default::default()
        }),
        ..Default::default()
    });
    let staged = stage_batch(
        tx,
        &v1::StageBatchRequest {
            meta: meta.clone(),
            batch_id: format!("batch-{id}"),
            purpose: Some(v1::StagePurpose::MessageBody as i32),
            ordinal: 0,
            digest: digest(&body),
            chunk: body,
            final_chunk: true,
        },
    )
    .expect("staged");
    let request = v1::SendRequest {
        meta,
        message_ref: staged.result,
        ..Default::default()
    };
    crate::mission::send(tx, &request).expect("sent");
    let open = open_sends(tx, id);
    assert_eq!(open.len(), 1, "{open:?}");
    open[0].clone()
}

/// The keys of the agent's Sends that are not done.
pub fn open_sends(tx: &mut Tx, id: &str) -> Vec<String> {
    flush(tx);
    let sql = "SELECT intent_key FROM outbox WHERE kind = ?1 AND target_id = ?2 AND state != 'done' ORDER BY 1";
    let mut rows = tx.sql.prepare(sql).expect("sql");
    rows.query_map([OUTBOX_KIND_SEND, id], |row| row.get(0))
        .expect("rows")
        .collect::<Result<_, _>>()
        .expect("keys")
}

pub fn row_state(tx: &Tx, key: &str) -> String {
    let sql = "SELECT state FROM outbox WHERE intent_key = ?1";
    tx.sql.query_row(sql, [key], |row| row.get(0)).expect("row")
}

pub fn payload(tx: &Tx, key: &str) -> serde_json::Value {
    let sql = "SELECT payload FROM outbox WHERE intent_key = ?1";
    let bytes: Vec<u8> = tx.sql.query_row(sql, [key], |row| row.get(0)).expect("row");
    serde_json::from_slice(&bytes).expect("json")
}

/// The payload without what a claim or a restamp may change: everything the agent is told, attachments included.
pub fn message(tx: &Tx, key: &str) -> serde_json::Value {
    let mut payload = payload(tx, key);
    let object = payload.as_object_mut().expect("object");
    for stamp in [
        "origin",
        "turn_generation",
        "claim",
        "pre_reservation_claim",
    ] {
        object.remove(stamp);
    }
    payload
}

/// A delivery that reserved its attempt and waits for the provider's answer.
pub struct Delivery {
    pub claim: OutboxClaim,
    pub attempt: TurnAttempt,
    pub pin_generation: u64,
}

pub fn claim(tx: &mut Tx, key: &str) -> OutboxClaim {
    match claim_intent(tx, key, true).expect("claim") {
        IntentClaim::Claimed(intent, _) => OutboxClaim {
            intent_key: key.to_owned(),
            claim_generation: intent.dispatch.claim_generation,
        },
        IntentClaim::Blocked(block) => panic!("blocked: {block:?}"),
        _ => panic!("the Send is not claimable"),
    }
}

pub fn blocked_by_hold(tx: &mut Tx, key: &str) -> bool {
    matches!(
        claim_intent(tx, key, true).expect("claim"),
        IntentClaim::Blocked(DispatchBlock::RecoveryHold)
    )
}

/// Reserves an attempt of `kind` for the claimed row.
pub fn reserve_as(tx: &mut Tx, claim: OutboxClaim, kind: AttemptKind) -> Delivery {
    let pin_generation = tx.get::<v1::Pin>(AGENT).expect("pin").generation;
    let meta = tx.internal().agents.get_mut(AGENT).expect("meta");
    let attempt = TurnAttempt {
        intent_key: claim.intent_key.clone(),
        turn_id: "turn-next".into(),
        turn_generation: meta.turn_generation + 1,
    };
    meta.active_attempt = Some(ActiveAttempt {
        intent_key: attempt.intent_key.clone(),
        turn_id: attempt.turn_id.clone(),
        turn_generation: attempt.turn_generation,
        kind,
        key: AttemptKey::default(),
        session_gen: 1,
        session_bind_token: String::new(),
        pin_generation,
        phase: AttemptPhase::Reserved,
    });
    Delivery {
        claim,
        attempt,
        pin_generation,
    }
}

/// Sends [`AGENT`] its task and reserves the delivery.
pub fn deliver(tx: &mut Tx) -> (String, Delivery) {
    let key = send(tx, AGENT, THREAD);
    let claim = claim(tx, &key);
    (key, reserve_as(tx, claim, AttemptKind::Send))
}

pub fn refuse(tx: &mut Tx, delivery: &Delivery, signal: &ProviderSignal) {
    let refused = outage_rejected_in_tx(
        tx,
        AGENT,
        &delivery.claim,
        &delivery.attempt,
        delivery.pin_generation,
        signal,
    );
    assert!(refused.expect("refusal"), "no fence moved");
}

/// The provider accepts the turn, then ends it with `signal`.
pub fn cut_off(tx: &mut Tx, delivery: &Delivery, signal: &ProviderSignal) {
    let sql = "UPDATE outbox SET state = 'done' WHERE intent_key = ?1";
    tx.sql
        .execute(sql, [&delivery.claim.intent_key])
        .expect("done");
    let meta = tx.internal().agents.get_mut(AGENT).expect("meta");
    meta.turn_id = delivery.attempt.turn_id.clone();
    meta.turn_generation = delivery.attempt.turn_generation;
    meta.turn_settled = false;
    meta.active_attempt.as_mut().expect("attempt").phase = AttemptPhase::Accepted {
        provider_turn_id: None,
    };
    set_agent_state(tx, AGENT, AgentState::Running).expect("running");
    let close = OutageClose {
        agent_id: AGENT,
        attempt: &delivery.attempt,
        pin_generation: delivery.pin_generation,
        signal,
    };
    outage_terminal_in_tx(tx, &close).expect("closed");
}

/// Marks [`ACCOUNT`] and holds the agent for it, as a refusal that nobody else admits does.
pub fn hold_for_login(tx: &mut Tx, id: &str) {
    assert!(mark_rejected(tx, ACCOUNT, &login()).expect("marked"));
    hold_for_sign_in(tx, id, ACCOUNT).expect("held");
}

pub fn sign_in(tx: &mut Tx) {
    assert!(accounts::confirm_credential(tx.sql, ACCOUNT, 1, 1).expect("confirmed"));
    credential_restored_in_tx(tx, ACCOUNT).expect("restored");
}

pub fn free(tx: &mut Tx, account: &str) {
    blockers::account_freed(tx, account, None);
}

/// The labels of the markers in [`AGENT`]'s thread.
pub fn markers(tx: &mut Tx) -> Vec<String> {
    flush(tx);
    let rows = tx.transcripts();
    let ids = rows.thread_item_ids(THREAD).expect("thread");
    let bodies = ids
        .iter()
        .filter_map(|id| rows.get(id).expect("readable")?.body);
    bodies
        .filter_map(|body| match body {
            v1::transcript_item::Body::Marker(marker) => Some(marker.label),
            _ => None,
        })
        .collect()
}

pub fn pinned_account(tx: &Tx, id: &str) -> Option<String> {
    tx.get::<v1::Pin>(id).map(|pin| pin.account_key.clone())
}

pub fn inbox(tx: &Tx, id: &str) -> Vec<String> {
    let inbox = tx.internal_ref().agents[id].system_inbox.iter();
    inbox.map(|wake| wake.key.clone()).collect()
}

pub fn marked(tx: &Tx) -> bool {
    login_rejected(tx, ACCOUNT)
}

pub fn hold_of(tx: &Tx, id: &str) -> Option<HoldReason> {
    let hold = tx.internal_ref().agents[id].hold.clone();
    hold.map(|hold| hold.reason)
}

pub fn state_of(tx: &Tx, id: &str) -> Option<AgentState> {
    agent_state(tx.get::<v1::Agent>(id).expect("agent"))
}

pub fn set_pause(tx: &mut Tx, phase: v1::PausePhase) {
    let mut mission = tx.get::<v1::Mission>("m1").cloned().expect("mission");
    mission.pause_phase = Some(phase as i32);
    tx.put(mission);
}

/// Marks the agent as a finished Stop leaves it, without the pin release.
pub fn stop(tx: &mut Tx) {
    let mut agent = tx.get::<v1::Agent>(AGENT).cloned().expect("agent");
    agent.state = Some(AgentState::Stopped as i32);
    tx.put(agent);
    let meta = tx.internal().agents.get_mut(AGENT).expect("meta");
    meta.explicit_stop = true;
}
