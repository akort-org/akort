//! Every key of the stored internal state is written, read back, and required.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

use super::super::flush::persist_snapshot;
use super::super::open::load_state;
use super::*;
use crate::state::*;
use crate::usage::UsageSample;

fn ledger() -> Connection {
    let mut sql = Connection::open_in_memory().expect("open");
    migrate_schema(&mut sql).expect("migrate");
    sql
}

fn one<V>(value: V) -> BTreeMap<String, V> {
    BTreeMap::from([("k".to_owned(), value)])
}

fn attempt() -> ActiveAttempt {
    ActiveAttempt {
        intent_key: "send:a".into(),
        turn_id: "t".into(),
        turn_generation: 2,
        kind: AttemptKind::Seed,
        key: AttemptKey::default(),
        session_gen: 4,
        session_bind_token: "tok".into(),
        pin_generation: 7,
        phase: AttemptPhase::Accepted {
            provider_turn_id: Some("p1".into()),
        },
    }
}

fn agent() -> AgentMeta {
    AgentMeta {
        mission_id: "m".into(),
        turn_id: "t".into(),
        turn_generation: 2,
        policy_id: Some("policy".into()),
        pending_route: Some(PendingRouteSwitch {
            route_bytes: vec![1],
            account_key: Some("acct".into()),
            context_policy: 1,
            requested_generation: 3,
            command_id: "c".into(),
            actor: "owner".into(),
            device_id: "d".into(),
            target_bytes: vec![2],
        }),
        review_binding: Some(ReviewBinding {
            admitted_review_id: Some("review-n-1".into()),
            ..Default::default()
        }),
        rotation: Some(RotationIntent {
            seed_ref: Some("seed".into()),
            ..Default::default()
        }),
        runtime_mode: Some(ScopedMode { mode: 1, scope: 2 }),
        system_inbox: vec![SystemWake {
            claimed_by: Some("send:a".into()),
            ..Default::default()
        }],
        wake_send: Some("send:w".into()),
        wake_retry_at_ms: Some(9),
        owned_files: vec!["src/lib.rs".into()],
        active_attempt: Some(attempt()),
        hold: Some(AgentHold {
            reason: HoldReason::SettleFailed {
                attempt: attempt(),
                usage: vec![UsageSample::default()],
                truncated_bytes: 9,
                truncated_rows: 2,
            },
            since_ms: 5,
        }),
        session_holds: one(1),
        owner_recovery: vec![OwnerRecovery {
            hold_id: 1,
            claim: 2,
        }],
        attempt_daemon: Some(AttemptDaemon {
            intent_key: "send:a".into(),
            turn_id: "t".into(),
            turn_generation: 2,
            instance: "i".into(),
            in_process: true,
        }),
        boot_absence: Some(attempt()),
        fresh_context_watermark: Some(3),
        ..Default::default()
    }
}

/// A state with an entry in every map.
fn populated() -> InternalState {
    let endpoint = AccountEndpoint {
        url: "https://x".into(),
        secret: Some(SecretRef::Env("KEY".into())),
    };
    let mut state = InternalState {
        seeded_atlas: true,
        sequence: 3,
        agent_ordinal: 1,
        agents: one(agent()),
        node_design_adoption: one(NodeDesignAdoption {
            design_bound: Some(DesignBinding {
                revision: 1,
                content_digest: Some("digest".into()),
                decision: DesignDecision::Approved,
                node_revision: 2,
            }),
            ..Default::default()
        }),
        accounts: one(AccountMeta {
            endpoint: Some(endpoint.clone()),
            codex_thread_totals: one(5),
            served_models: Some(ServedModels {
                endpoint: Some(endpoint.clone()),
                models: one("label".to_owned()),
                efforts: one(vec!["high".to_owned()]),
                partial: true,
            }),
            ..Default::default()
        }),
        missions: one(MissionMeta {
            checkpoint: Some(MissionCheckpoint::default()),
            auto_title_pending: Some(PendingAutoTitle::default()),
            ..Default::default()
        }),
        review_slots: one(1),
        policy_active_ordinal: one(1),
        resources: one(ResourceMeta::default()),
        staged_bindings: one(StagedBinding::default()),
        device_credentials: one("digest".to_owned()),
        inference_reservations: one(InferenceReservation::default()),
        transfer_acknowledgments: one(TransferAck::default()),
        uncertain_outbox_intents: one("why".to_owned()),
        removed_watcher_missions: one("m".to_owned()),
        removed_watcher_targets: one(RemovedWatcherTarget::default()),
        wave_meta: one(WaveMeta {
            wake_pending: Some(WakeRecord::default()),
            ..Default::default()
        }),
        lease_scopes: one(LeaseScope {
            scope_id: "lease-1".into(),
            state: LeaseScopeState::Active,
            created: true,
            covered: true,
            granted_revision: 1,
            parent: Some(ScopeParent { dev: 1, ino: 2 }),
            reservations: BTreeSet::from(["r".to_owned()]),
            members: BTreeSet::from(["1:2".to_owned()]),
            granted_agents: vec!["a1".to_owned()],
            moved: true,
            sandboxes: HeldSandboxes::Known(vec![SandboxInit {
                session: "1:2".into(),
                pid: 42,
                start_identity: "s1".into(),
            }]),
        }),
        route_endpoints: one(endpoint),
        queued_send_meta: one(QueuedSendMeta {
            citations: vec![QueuedCitation::default()],
            attachments: vec![vec![1]],
            ..Default::default()
        }),
        node_specs: one(NodeSpecMeta::default()),
        lane_pr_order: one(vec!["pr-1".to_owned(), "pr-2".to_owned()]),
        ..Default::default()
    };
    let node = NodeMeta {
        mission_id: "m".into(),
        attestation: Some(Attestation {
            diffstat: Some(DiffCounts::default()),
            failed_entries: vec![FailedEntry::default()],
            ..Default::default()
        }),
        review_rounds: 2,
        ..Default::default()
    };
    state.nodes.insert("n".into(), node);
    state
}

fn load_json(sql: &Connection, json: &Value) -> Result<InternalState, DaemonError> {
    let update = "UPDATE state_snapshots SET body = ?1, codec = 0";
    let changed = sql.execute(update, [json.to_string()]).expect("store");
    assert_eq!(changed, 1);
    load_state(sql).map(|state| state.internal)
}

#[test]
fn a_default_and_a_populated_state_round_trip() {
    let sql = ledger();
    let populated = populated();
    let json = serde_json::to_value(&populated).expect("json");
    for (key, value) in json.as_object().expect("an object") {
        let empty = value.as_object().is_some_and(|map| map.is_empty());
        assert!(!empty, "populated() leaves {key} empty");
    }
    for state in [InternalState::default(), populated] {
        persist_snapshot(&sql, 1, &state).expect("persist");
        assert_eq!(load_state(&sql).expect("load").internal, state);
    }
}

/// Loads the stored snapshot once without each of `keys` of the object at `at`.
fn assert_required(sql: &Connection, stored: &Value, at: &str, keys: &[String]) {
    assert!(!keys.is_empty(), "no keys at {at:?}");
    for key in keys {
        let mut cut = stored.clone();
        let object = cut.pointer_mut(at).and_then(Value::as_object_mut);
        let removed = object.expect("an object").remove(key);
        assert!(removed.is_some(), "{at}/{key} is not stored");
        match load_json(sql, &cut) {
            Err(DaemonError::Corrupt(_)) => {}
            other => panic!("loaded without {at}/{key}: {other:?}"),
        }
    }
}

#[test]
fn a_snapshot_missing_a_required_key_is_refused() {
    let sql = ledger();
    let state = populated();
    persist_snapshot(&sql, 1, &state).expect("persist");
    let stored = serde_json::to_value(&state).expect("json");
    assert_eq!(load_json(&sql, &stored).expect("the whole state"), state);

    let top: Vec<String> = stored.as_object().expect("state").keys().cloned().collect();
    assert_required(&sql, &stored, "", &top);

    // An absent `Option` still reads as `None`; those are the keys a default agent stores as null.
    let agent = serde_json::to_value(AgentMeta::default()).expect("json");
    let agent = agent.as_object().expect("agent").iter();
    let required = agent.filter(|(_, value)| !value.is_null());
    let required: Vec<String> = required.map(|(key, _)| key.clone()).collect();
    assert_required(&sql, &stored, "/agents/k", &required);
}
