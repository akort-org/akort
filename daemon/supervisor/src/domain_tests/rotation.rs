mod open_question;
mod seeds;
mod sink;

use std::sync::Arc;

use akort_daemon_mission::mission::rotation::*;
use akort_daemon_mission::mission::test_support::restart_in_tx;
use akort_proto::v1::{self, IssueCode};
use prost::Message;
use rusqlite::params;

use crate::clock::ManualClock;
use crate::daemon::{AkortDaemon, DaemonConfig};
use crate::fixture::at;
use crate::state::{AgentMeta, RotationState, agent_state};
use crate::test_support::TempDir;
use crate::usage::{ADVISORY_MARKER_PREFIX, SampleSession};

const LEAD: &str = "agent-rot-lead";

const CHILD: &str = "agent-rot-child";

const THREAD: &str = "thread-rot-lead";

const MISSION: &str = "mission-rot";

const WAVE: &str = "wave-rot";

const LOCK: &str = "lock-rot";

async fn setup(objective: &str) -> (TempDir, Arc<AkortDaemon>) {
    let dir = TempDir::new("rotation");
    let daemon = crate::domain_tests::open(
        DaemonConfig::new(&dir.0).with_clock(Arc::new(ManualClock::new(at(10, 50)))),
    )
    .unwrap();
    let objective = objective.to_owned();
    daemon
        .host(move |tx| {
            tx.put(v1::Mission {
                r#ref: Some(tx.make_ref("missions", MISSION, 1)),
                ..Default::default()
            });
            for (id, parent, thread, role) in [
                (LEAD, "agent-rot-root", THREAD, "lead"),
                (CHILD, LEAD, "thread-rot-child", "implementer"),
            ] {
                tx.put(v1::Agent {
                    r#ref: Some(tx.make_ref("agents", id, 1)),
                    parent_id: Some(parent.into()),
                    thread_id: thread.into(),
                    role_key: role.into(),
                    state: Some(v1::AgentState::Running as i32),
                    child_count: u64::from(id == LEAD),
                    wave_id: Some(WAVE.into()),
                    ..Default::default()
                });
                tx.internal().agents.insert(
                    id.into(),
                    AgentMeta {
                        mission_id: MISSION.into(),
                        turn_id: format!("turn-{id}"),
                        ..Default::default()
                    },
                );
            }
            tx.put(v1::Pin {
                r#ref: Some(tx.make_ref("pins", LEAD, 1)),
                agent_id: LEAD.into(),
                route: Some(v1::RouteTarget {
                    harness_key: "claude".into(),
                    model_key: "opus".into(),
                    ..Default::default()
                }),
                account_key: "acct".into(),
                generation: 3,
                ..Default::default()
            });
            tx.put(v1::FileLock {
                r#ref: Some(tx.make_ref("file_locks", LOCK, 1)),
                canonical_path: "src/lib.rs".into(),
                holder_lane_id: LEAD.into(),
                ownership_version: 4,
                ..Default::default()
            });
            tx.sql
                .execute(
                    "INSERT INTO session_handles (agent_id, harness_key, provider_key, account_key, state, session_gen)
                         VALUES (?1, 'claude', 'anthropic', 'acct', 'warm', 2)",
                    params![LEAD],
                )
                .unwrap();
            let scope = ledger(objective);
            tx.sql
                .execute(
                    "INSERT INTO scope_ledgers (mission_id, agent_id, revision, body, updated_at) VALUES (?1, ?2, 1, ?3, 'now')",
                    params![MISSION, LEAD, scope.encode_to_vec()],
                )
                .unwrap();
            Ok(())
        })
        .await
        .unwrap()
        .unwrap();
    (dir, daemon)
}

fn ledger(objective: String) -> v1::LeadScope {
    v1::LeadScope {
        mission_id: MISSION.into(),
        agent_id: LEAD.into(),
        objective,
        locked_decisions: vec![v1::LockedDecision {
            text: "keep the wire additive".into(),
            adr_ref: None,
        }],
        criteria: vec![
            v1::ScopeCriterion {
                id: "c-open".into(),
                description: "rotation applies".into(),
                ..Default::default()
            },
            v1::ScopeCriterion {
                id: "c-done".into(),
                description: "already verified".into(),
                state: Some(v1::ScopeCriterionState::Verified as i32),
                ..Default::default()
            },
        ],
        ..Default::default()
    }
}

const LIVE_SESSION: u64 = 2;

const ACCOUNT_A: &str = "acct";

const ACCOUNT_B: &str = "acct-b";

fn session_on(account: &str, session_gen: u64) -> SampleSession {
    SampleSession {
        harness_key: "claude".into(),
        provider_key: "anthropic".into(),
        account_key: account.into(),
        session_gen,
    }
}

async fn observe_from(
    daemon: &AkortDaemon,
    tokens: u64,
    session: Option<SampleSession>,
) -> ObserveOutcome {
    daemon
        .host(move |tx| arm_rotation_in_tx(tx, LEAD, tokens, session.as_ref()))
        .await
        .unwrap()
        .unwrap()
}

/// Samples on account A at `session_gen`.
async fn observe_agent(
    daemon: &AkortDaemon,
    agent: &'static str,
    tokens: u64,
    session_gen: Option<u64>,
) -> ObserveOutcome {
    let session = session_gen.map(|gen_| session_on(ACCOUNT_A, gen_));
    daemon
        .host(move |tx| arm_rotation_in_tx(tx, agent, tokens, session.as_ref()))
        .await
        .unwrap()
        .unwrap()
}

/// Repins the lead to account B (pin generation 4) with a warm B session at `session_gen`.
async fn repin_to_b(daemon: &AkortDaemon, session_gen: u64) {
    daemon
        .host(move |tx| {
            let mut pin = tx.get::<v1::Pin>(LEAD).cloned().unwrap();
            pin.account_key = ACCOUNT_B.into();
            pin.generation = 4;
            tx.put(pin);
            tx.sql
                .execute(
                    "INSERT INTO session_handles (agent_id, harness_key, provider_key, account_key, state, session_gen)
                         VALUES (?1, 'claude', 'anthropic', ?2, 'warm', ?3)",
                    params![LEAD, ACCOUNT_B, session_gen as i64],
                )
                .unwrap();
            Ok(())
        })
        .await
        .unwrap()
        .unwrap();
}

async fn observe(daemon: &AkortDaemon, tokens: u64) -> ObserveOutcome {
    observe_agent(daemon, LEAD, tokens, Some(LIVE_SESSION)).await
}

async fn set_live_session(daemon: &AkortDaemon, session_gen: u64) {
    daemon
        .host(move |tx| {
            tx.sql
                .execute(
                    "UPDATE session_handles SET session_gen = ?2 WHERE agent_id = ?1 AND account_key = ?3",
                    params![LEAD, session_gen as i64, ACCOUNT_A],
                )
                .unwrap();
            Ok(())
        })
        .await
        .unwrap()
        .unwrap();
}

fn quiet(outcome: &ObserveOutcome) -> bool {
    outcome.advised_gen.is_none() && outcome.recorded.is_none()
}

async fn apply(daemon: &AkortDaemon, rotation_gen: u64) -> Result<bool, Option<IssueCode>> {
    daemon
        .host(move |tx| apply_rotation_in_tx(tx, LEAD, rotation_gen))
        .await
        .unwrap()
        .map_err(|r| r.code())
}

async fn edit_meta(daemon: &AkortDaemon, edit: impl FnOnce(&mut AgentMeta) + Send + 'static) {
    daemon
        .host(move |tx| {
            edit(tx.internal().agents.get_mut(LEAD).unwrap());
            Ok(())
        })
        .await
        .unwrap()
        .unwrap();
}

/// Marks every queued outbox row done, as delivering it would.
async fn finish_queued_work(daemon: &AkortDaemon) {
    daemon
        .host(|tx| {
            tx.sql
                .execute("UPDATE outbox SET state = 'done'", [])
                .unwrap();
            Ok(())
        })
        .await
        .unwrap()
        .unwrap();
}

fn meta(daemon: &AkortDaemon) -> AgentMeta {
    daemon.read(|s| s.internal.agents.get(LEAD).cloned().unwrap())
}

fn markers(daemon: &AkortDaemon) -> Vec<v1::TranscriptItem> {
    daemon.transcript_rows(THREAD).expect("rows")
}

fn label(item: &v1::TranscriptItem) -> &str {
    match &item.body {
        Some(v1::transcript_item::Body::Marker(m)) => &m.label,
        _ => "",
    }
}

fn seed_of(daemon: &AkortDaemon, rotation_gen: u64) -> Option<String> {
    let marked = format!("rotation_seed:{rotation_gen}");
    let mut rows = markers(daemon).into_iter();
    let marker = rows.find(|i| label(i) == marked).unwrap();
    daemon.read(|s| seed_line(s, &marker))
}

fn advisories(daemon: &AkortDaemon) -> usize {
    markers(daemon)
        .iter()
        .filter(|i| matches!(&i.body, Some(v1::transcript_item::Body::Marker(m)) if m.marker_id.starts_with(ADVISORY_MARKER_PREFIX)))
        .count()
}

#[tokio::test]
async fn a_queued_sample_from_before_a_fresh_restart_never_arms_the_fresh_session() {
    let (_dir, daemon) = setup("ship").await;
    daemon
        .host(|tx| restart_in_tx(tx, LEAD.into(), v1::ContextPolicy::Fresh, None, None).map(|_| ()))
        .await
        .unwrap()
        .unwrap();
    set_live_session(&daemon, 3).await;
    let late = observe_agent(&daemon, LEAD, 195_000, Some(2)).await;
    assert!(quiet(&late), "old session's queued 195k sample");
    assert_eq!(
        meta(&daemon).last_context_tokens,
        195_000,
        "tokens still persist"
    );
    assert_eq!(meta(&daemon).rotation, None);

    let fresh = observe_agent(&daemon, LEAD, 190_000, Some(3)).await;
    assert_eq!(
        fresh.recorded.unwrap().target_session_gen,
        4,
        "the live session arms at 190k"
    );
    daemon.shutdown();
}

#[tokio::test]
async fn an_intent_recorded_before_the_session_moved_is_never_applied_to_the_new_one() {
    let (_dir, daemon) = setup("ship").await;
    observe(&daemon, 195_000).await.recorded.unwrap();
    edit_meta(&daemon, |m| m.turn_settled = true).await;
    set_live_session(&daemon, 3).await;
    let before = markers(&daemon);
    assert_eq!(apply(&daemon, 1).await, Err(Some(IssueCode::StaleTurn)));
    assert_eq!(markers(&daemon), before, "the new session is not restarted");
    assert_eq!(
        meta(&daemon).rotation.unwrap().state,
        RotationState::Pending
    );
    daemon.shutdown();
}

#[tokio::test]
async fn rotation_source_matches_full_identity_not_generation_alone() {
    let (_dir, daemon) = setup("ship").await;
    let intent = observe(&daemon, 195_000).await.recorded.unwrap();
    let rotation = restart_rotation(&intent, 0).unwrap();
    let key = |account: &str| akort_providers::pool::SessionKey {
        agent_id: LEAD.into(),
        harness_key: "claude".into(),
        provider_key: "anthropic".into(),
        account_key: account.into(),
    };
    let gen_ = LIVE_SESSION as i64;
    let (same, other_account, other_gen) = daemon
        .host(move |tx| {
            Ok((
                is_rotation_source(tx, &rotation, &key(ACCOUNT_A), gen_),
                is_rotation_source(tx, &rotation, &key(ACCOUNT_B), gen_),
                is_rotation_source(tx, &rotation, &key(ACCOUNT_A), gen_ + 1),
            ))
        })
        .await
        .unwrap()
        .unwrap();
    assert!(same);
    assert!(
        !other_account,
        "an old account's handle at the same gen is not the source"
    );
    assert!(!other_gen);
    daemon.shutdown();
}

#[tokio::test]
async fn a_sample_without_session_identity_persists_tokens_only() {
    let (_dir, daemon) = setup("ship").await;
    let outcome = observe_agent(&daemon, LEAD, 230_000, None).await;
    assert!(quiet(&outcome));
    assert_eq!(meta(&daemon).last_context_tokens, 230_000);
    assert_eq!(meta(&daemon).rotation, None);
    assert_eq!(advisories(&daemon), 0);
    daemon.shutdown();
}

#[tokio::test]
async fn the_replaced_session_cannot_arm_again_after_an_applied_rotation() {
    let (_dir, daemon) = setup("ship").await;
    observe(&daemon, 195_000).await.recorded.unwrap();
    edit_meta(&daemon, |m| m.turn_settled = true).await;
    daemon.apply_rotation(LEAD, 1).await.unwrap();
    assert!(
        quiet(&observe(&daemon, 200_000).await),
        "session 2 was rotated away even though its row has not moved yet"
    );
    assert_eq!(meta(&daemon).rotation.unwrap().rotation_gen, 1);
    set_live_session(&daemon, 3).await;
    let next = observe_agent(&daemon, LEAD, 191_000, Some(3)).await;
    assert_eq!(next.advised_gen, Some(2));
    assert_eq!(next.recorded.unwrap().rotation_gen, 2);
    daemon.shutdown();
}

#[tokio::test]
async fn threshold_edges_advise_at_160k_and_record_at_the_190k_cap() {
    let (_dir, daemon) = setup("ship").await;
    assert_eq!(
        daemon.read(|s| hard_cap(s, LEAD)),
        ROTATION_CAP_SMALL_WINDOW_TOKENS
    );
    assert_eq!(observe(&daemon, 159_999).await, ObserveOutcome::default());
    assert_eq!(meta(&daemon).last_context_tokens, 159_999);
    let at_160k = observe(&daemon, 160_000).await;
    assert_eq!((at_160k.advised_gen, at_160k.recorded), (Some(1), None));
    assert_eq!(observe(&daemon, 189_999).await, ObserveOutcome::default());
    let intent = observe(&daemon, 190_000).await.recorded.unwrap();
    assert_eq!(
        (
            intent.rotation_gen,
            intent.target_session_gen,
            intent.observed_tokens
        ),
        (1, 3, 190_000)
    );
    assert_eq!((intent.turn_generation, intent.pin_generation), (1, 3));
    assert_eq!(intent.state, RotationState::Pending);
    assert_eq!(meta(&daemon).rotation, Some(intent));
    let at_cap = observe(&daemon, 220_000).await;
    assert!(
        quiet(&at_cap),
        "a live pending intent is not re-recorded and the advisory stays one-shot"
    );
    assert_eq!(advisories(&daemon), 1);
    daemon.shutdown();
}

#[tokio::test]
async fn non_rotating_roles_only_store_tokens() {
    let (_dir, daemon) = setup("ship").await;
    assert_eq!(
        observe_agent(&daemon, CHILD, 250_000, None).await,
        ObserveOutcome::default(),
        "the role comes from the agent row under the writer"
    );
    let child = daemon.read(|s| s.internal.agents.get(CHILD).cloned().unwrap());
    assert_eq!((child.last_context_tokens, child.rotation), (250_000, None));
    daemon
        .host(|tx| {
            let mut lead = tx.get::<v1::Agent>(LEAD).cloned().unwrap();
            lead.role_key = "sub_coordinator".into();
            tx.put(lead);
            Ok(())
        })
        .await
        .unwrap()
        .unwrap();
    assert!(observe(&daemon, 250_000).await.recorded.is_some());
    daemon.shutdown();
}

#[tokio::test]
async fn stale_fences_block_apply_and_a_later_sample_supersedes() {
    let (_dir, daemon) = setup("ship").await;
    observe(&daemon, 195_000).await.recorded.unwrap();
    assert_eq!(
        apply(&daemon, 1).await,
        Err(Some(IssueCode::GateBlocked)),
        "turn not settled"
    );
    edit_meta(&daemon, |m| {
        m.turn_generation += 1;
        m.turn_settled = true;
    })
    .await;
    assert_eq!(apply(&daemon, 1).await, Err(Some(IssueCode::StaleTurn)));
    assert_eq!(
        meta(&daemon).rotation.unwrap().state,
        RotationState::Pending
    );
    assert!(
        markers(&daemon)
            .iter()
            .all(|i| !label(i).starts_with("restarted:"))
    );

    let refreshed = observe(&daemon, 196_000).await;
    assert_eq!(
        refreshed.advised_gen, None,
        "same session: gen 1 is refreshed in place, so its advisory is not repeated"
    );
    let refreshed = refreshed.recorded.unwrap();
    assert_eq!(
        (
            refreshed.rotation_gen,
            refreshed.turn_generation,
            refreshed.target_session_gen
        ),
        (1, 2, 3)
    );
    assert_eq!(
        refreshed.seed_ref.as_deref(),
        Some(seed_record_id(LEAD, 1).as_str())
    );
    assert_eq!(
        apply(&daemon, 2).await,
        Err(Some(IssueCode::StaleTurn)),
        "no gen 2 exists"
    );
    daemon
        .host(|tx| {
            let mut pin = tx.get::<v1::Pin>(LEAD).cloned().unwrap();
            pin.generation += 1;
            tx.put(pin);
            Ok(())
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        apply(&daemon, 1).await,
        Err(Some(IssueCode::StaleTurn)),
        "pin moved"
    );
    daemon.shutdown();
}

#[tokio::test]
async fn a_pending_intent_of_a_replaced_session_is_superseded_by_the_next_generation() {
    let (_dir, daemon) = setup("ship").await;
    observe(&daemon, 195_000).await.recorded.unwrap();
    set_live_session(&daemon, 3).await;
    let superseded = observe_agent(&daemon, LEAD, 196_000, Some(3)).await;
    assert_eq!(superseded.advised_gen, Some(2));
    let superseded = superseded.recorded.unwrap();
    assert_eq!(
        (superseded.rotation_gen, superseded.target_session_gen),
        (2, 4)
    );
    assert_eq!(
        apply(&daemon, 1).await,
        Err(Some(IssueCode::StaleTurn)),
        "old gen is stale"
    );
    daemon
        .host(|tx| {
            let mut pin = tx.get::<v1::Pin>(LEAD).cloned().unwrap();
            pin.generation += 1;
            tx.put(pin);
            Ok(())
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        apply(&daemon, 2).await,
        Err(Some(IssueCode::StaleTurn)),
        "pin moved"
    );
    daemon.shutdown();
}

#[tokio::test]
async fn stopped_or_recovery_paused_agents_neither_record_nor_apply() {
    let (_dir, daemon) = setup("ship").await;
    observe(&daemon, 195_000).await.recorded.unwrap();
    edit_meta(&daemon, |m| {
        m.turn_settled = true;
        m.recovery_paused = true;
    })
    .await;
    daemon
        .host(|tx| {
            let mut agent = tx.get::<v1::Agent>(LEAD).cloned().unwrap();
            agent.state = Some(v1::AgentState::Stopped as i32);
            tx.put(agent);
            Ok(())
        })
        .await
        .unwrap()
        .unwrap();
    let before = markers(&daemon);
    assert_eq!(apply(&daemon, 1).await, Err(Some(IssueCode::GateBlocked)));
    let m = meta(&daemon);
    assert!(m.recovery_paused);
    assert_eq!(m.rotation.unwrap().state, RotationState::Pending);
    let state = daemon.read(|s| agent_state(s.get::<v1::Agent>(LEAD).unwrap()));
    assert_eq!(state, Some(v1::AgentState::Stopped));
    assert_eq!(markers(&daemon), before);

    edit_meta(&daemon, |m| m.turn_generation += 1).await;
    assert!(
        quiet(&observe(&daemon, 230_000).await),
        "no advisory or replacement intent for a paused agent"
    );
    assert_eq!(meta(&daemon).rotation.unwrap().rotation_gen, 1);
    daemon.shutdown();
}

#[tokio::test]
async fn an_equal_generation_repin_never_arms_from_the_old_account() {
    let (_dir, daemon) = setup("ship").await;
    set_live_session(&daemon, 1).await;
    repin_to_b(&daemon, 1).await;
    let late_a = observe_from(&daemon, 195_000, Some(session_on(ACCOUNT_A, 1))).await;
    assert!(
        quiet(&late_a),
        "A's queued sample at gen 1 is not B's gen 1"
    );
    assert_eq!(meta(&daemon).rotation, None);
    assert_eq!(meta(&daemon).last_context_tokens, 195_000);
    let b = observe_from(&daemon, 195_000, Some(session_on(ACCOUNT_B, 1))).await;
    let intent = b.recorded.unwrap();
    assert_eq!(
        (
            intent.rotation_gen,
            intent.target_session_gen,
            intent.pin_generation
        ),
        (1, 2, 4)
    );
    daemon.shutdown();
}

#[tokio::test]
async fn a_rotation_on_a_never_has_its_seed_overwritten_by_b() {
    let (_dir, daemon) = setup("seeded on a").await;
    observe(&daemon, 195_000).await.recorded.unwrap();
    edit_meta(&daemon, |m| m.turn_settled = true).await;
    daemon.apply_rotation(LEAD, 1).await.unwrap();
    let seed_of = |gen_: u64| seed_of(&daemon, gen_).unwrap();
    let a_seed = seed_of(1);

    repin_to_b(&daemon, 2).await;
    let b = observe_from(&daemon, 195_000, Some(session_on(ACCOUNT_B, 2))).await;
    let intent = b.recorded.unwrap();
    assert_eq!((intent.rotation_gen, intent.target_session_gen), (2, 3));
    assert_ne!(
        intent.seed_ref.as_deref(),
        Some(seed_record_id(LEAD, 1).as_str())
    );
    assert_eq!(
        seed_of(1),
        a_seed,
        "A's applied seed still resolves unchanged"
    );
    edit_meta(&daemon, |m| m.turn_settled = true).await;
    assert_eq!(
        apply(&daemon, 2).await,
        Err(Some(IssueCode::GateBlocked)),
        "gen 1's restart is still queued"
    );
    finish_queued_work(&daemon).await;
    daemon.apply_rotation(LEAD, 2).await.unwrap();
    assert!(seed_of(2).starts_with("Rotation seed (gen 2)"));
    assert_eq!(seed_of(1), a_seed);
    daemon.shutdown();
}

#[tokio::test]
async fn a_restart_queued_before_the_row_advances_leaves_its_intent_inert() {
    let (_dir, daemon) = setup("ship").await;
    daemon
        .host(|tx| restart_in_tx(tx, LEAD.into(), v1::ContextPolicy::Fresh, None, None).map(|_| ()))
        .await
        .unwrap()
        .unwrap();
    let outgoing = observe(&daemon, 195_000).await;
    assert!(
        outgoing.recorded.is_some(),
        "the row has not advanced, so the outgoing session still looks live"
    );
    set_live_session(&daemon, 3).await;
    edit_meta(&daemon, |m| m.turn_settled = true).await;
    let before = markers(&daemon);
    assert_eq!(apply(&daemon, 1).await, Err(Some(IssueCode::StaleTurn)));
    assert_eq!(
        markers(&daemon),
        before,
        "the fresh session is never restarted"
    );
    let fresh = observe_agent(&daemon, LEAD, 196_000, Some(3)).await;
    assert_eq!(
        fresh.recorded.unwrap().rotation_gen,
        2,
        "the fresh session arms its own intent"
    );
    daemon.shutdown();
}

#[tokio::test]
async fn abandon_closes_only_the_applied_generation_and_blocks_rearming_that_session() {
    let (_dir, daemon) = setup("ship").await;
    observe(&daemon, 195_000).await.recorded.unwrap();
    async fn abandon(daemon: &AkortDaemon, gen_: u64) -> bool {
        daemon
            .host(move |tx| Ok(abandon_in_tx(tx, LEAD, gen_)))
            .await
            .unwrap()
            .unwrap()
    }
    assert!(
        !abandon(&daemon, 1).await,
        "a Pending intent is not abandoned"
    );
    edit_meta(&daemon, |m| m.turn_settled = true).await;
    daemon.apply_rotation(LEAD, 1).await.unwrap();
    assert!(!abandon(&daemon, 2).await);
    assert!(abandon(&daemon, 1).await);
    assert!(!abandon(&daemon, 1).await, "already closed");
    assert_eq!(
        meta(&daemon).rotation.unwrap().state,
        RotationState::Abandoned
    );
    finish_queued_work(&daemon).await;
    edit_meta(&daemon, |m| m.turn_generation += 1).await;
    assert!(quiet(&observe(&daemon, 230_000).await));
    daemon.shutdown();
}

#[tokio::test]
async fn below_the_advisory_threshold_no_session_lookup_is_needed() {
    let (_dir, daemon) = setup("ship").await;
    daemon
        .host(|tx| {
            tx.sql
                .execute(
                    "DELETE FROM session_handles WHERE agent_id = ?1",
                    params![LEAD],
                )
                .unwrap();
            Ok(())
        })
        .await
        .unwrap()
        .unwrap();
    let below = observe_from(&daemon, 159_999, Some(session_on(ACCOUNT_B, 9))).await;
    assert!(quiet(&below));
    assert_eq!(meta(&daemon).last_context_tokens, 159_999);
    daemon.shutdown();
}
