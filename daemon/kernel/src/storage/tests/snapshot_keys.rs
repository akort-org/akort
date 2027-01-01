//! Every field of the stored internal state is written, read back, and required.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

use super::super::open::load_state;
use super::internal_rows::save;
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
        attempt_governance: Some(AttemptGovernance {
            intent_key: "send:a".into(),
            turn_id: "t".into(),
            turn_generation: 2,
            admitted: "{}".into(),
            output_released: true,
        }),
        boot_absence: Some(attempt()),
        fresh_context_watermark: Some(3),
        checkout: Some(AgentCheckout {
            state: CheckoutState::Ready,
            origin: CheckoutOrigin::Agent("a0".into()),
            generation: 2,
            path: "/w/a".into(),
            cwd: "/w/a/sub".into(),
            bound_root: "/w".into(),
            branch: "akort/a".into(),
            base_branch: Some("main".into()),
            base_sha: Some("b1".into()),
            tip_sha: Some("b2".into()),
            adopted: true,
            was_ready: true,
            stale_sessions: vec![("s1".into(), 4)],
            kept: Some("dirty".into()),
            error: Some("why".into()),
        }),
        checkout_from: Some("a0".into()),
        spawn_route: Some(SpawnRoute {
            pool_hint: Some("pool".into()),
        }),
        last_turn_end: Some(TurnEnd {
            turn_id: "t".into(),
            turn_generation: 2,
            completed: true,
            reason: Some("done".into()),
        }),
        terminal_seq: 4,
        open_results: vec![TerminalResult {
            seq: 4,
            state: 5,
            turn_id: "t".into(),
            turn_generation: 2,
            reason: Some("done".into()),
            artifact_id: "art".into(),
        }],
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
            worktree_policy: Some(2),
            work_revision: 6,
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
            consumed_results: vec![("a1".to_owned(), 4)],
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

fn json(value: &impl serde::Serialize) -> Value {
    serde_json::to_value(value).expect("json")
}

fn load(sql: &Connection) -> Result<InternalState, DaemonError> {
    load_state(sql).map(|state| state.internal)
}

/// Loads the state with `body` stored under `key`.
fn load_with(sql: &Connection, key: &str, body: &Value) -> Result<InternalState, DaemonError> {
    let update = "UPDATE state_snapshots SET body = ?1, codec = 0 WHERE key = ?2";
    let changed = sql.execute(update, params![body.to_string(), key]);
    assert_eq!(changed.expect("store"), 1, "{key}");
    load(sql)
}

#[test]
fn a_default_and_a_populated_state_round_trip() {
    let sql = ledger();
    let populated = populated();
    for (key, value) in json(&populated).as_object().expect("an object") {
        let empty = value.as_object().is_some_and(|map| map.is_empty());
        assert!(!empty, "populated() leaves {key} empty");
    }
    let empty = InternalState::default();
    for (before, now) in [(&empty, &empty), (&empty, &populated), (&populated, &empty)] {
        save(&sql, before, now);
        assert!(load(&sql).expect("load") == *now);
    }
}

/// Asserts that each of `fields` differs from its default, so that a round trip proves it is stored.
fn assert_set<T: Default + serde::Serialize>(stored: &T, fields: &[&str]) {
    let (stored, default) = (json(stored), json(&T::default()));
    for field in fields {
        let was = default.get(field).expect("a known field");
        assert_ne!(stored.get(field), Some(was), "{field} is at its default");
    }
}

#[test]
fn the_fields_added_for_checkouts_and_results_survive_a_reload() {
    let sql = ledger();
    save(&sql, &InternalState::default(), &populated());
    let state = load(&sql).expect("load");
    assert_set(
        &state.agents["k"],
        &[
            "checkout",
            "attempt_governance",
            "checkout_from",
            "spawn_route",
            "last_turn_end",
            "terminal_seq",
            "open_results",
        ],
    );
    assert_set(&state.missions["k"], &["worktree_policy", "work_revision"]);
    assert_set(&state.wave_meta["k"], &["consumed_results"]);
    let sandboxes = &state.lease_scopes["k"].sandboxes;
    assert_ne!(*sandboxes, HeldSandboxes::default());
    assert!(matches!(sandboxes, HeldSandboxes::Known(held) if held.len() == 1));
}

/// Loads the state once without each of `fields` of the row `key`.
fn assert_required(sql: &Connection, key: &str, stored: &Value, fields: &[String]) {
    assert!(!fields.is_empty(), "no fields in {key}");
    for field in fields {
        let mut cut = stored.clone();
        let removed = cut.as_object_mut().expect("an object").remove(field);
        assert!(removed.is_some(), "{key}: {field} is not stored");
        match load_with(sql, key, &cut) {
            Err(DaemonError::Corrupt(_)) => {}
            other => panic!("loaded {key} without {field}: {other:?}"),
        }
    }
    load_with(sql, key, stored).expect("the whole row");
}

#[test]
fn a_row_missing_a_required_field_is_refused() {
    let sql = ledger();
    let state = populated();
    save(&sql, &InternalState::default(), &state);

    let scalars = serde_json::json!({
        "seeded_atlas": state.seeded_atlas,
        "sequence": state.sequence,
        "agent_ordinal": state.agent_ordinal,
    });
    let fields: Vec<String> = scalars
        .as_object()
        .expect("scalars")
        .keys()
        .cloned()
        .collect();
    assert_required(&sql, "scalars", &scalars, &fields);

    // An absent `Option` still reads as `None`; those are the fields a default agent stores as null.
    let default = json(&AgentMeta::default());
    let required = default.as_object().expect("agent").iter();
    let required = required.filter(|(_, value)| !value.is_null());
    let required: Vec<String> = required.map(|(field, _)| field.clone()).collect();
    assert_required(&sql, "agents/k", &json(&state.agents["k"]), &required);
    assert!(load(&sql).expect("load") == state);
}
