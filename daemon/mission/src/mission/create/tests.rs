//! What a new mission stores about its folder, and what holds its goal back.

use akort_daemon_kernel::identity::ActorKind;
use chrono::{TimeZone, Utc};
use rusqlite::params;

use super::*;
use crate::error::{DaemonError, issue};
use crate::harness::session_store::DispatchBlock;
use crate::mission::{IntentClaim, OUTBOX_KIND_SEND, claim_intent};
use crate::state::{AccountMeta, AgentCheckout, CheckoutOrigin, CheckoutState, DaemonState};
use crate::storage::run_detached;

const PROJECT: &str = "p1";
const ACCOUNT: &str = "acct";
const POOL: &str = "pool";

fn route() -> v1::RouteTarget {
    v1::RouteTarget {
        harness_key: "codex".into(),
        model_key: "gpt".into(),
        pool_key: POOL.into(),
        execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
        ..Default::default()
    }
}

/// A project and one free account.
fn world(body: impl FnOnce(&mut Tx) -> Result<(), Rejection>) {
    let now = Utc.timestamp_opt(1_000, 0).unwrap();
    run_detached(&mut DaemonState::default(), "env", now, |tx| {
        tx.put(v1::Project {
            r#ref: Some(tx.make_ref("projects", PROJECT, 1)),
            name: "Project".into(),
            ..Default::default()
        });
        tx.put(v1::Account {
            r#ref: Some(tx.make_ref("accounts", ACCOUNT, 1)),
            harness_key: "codex".into(),
            status: Some(v1::AccountLifecycleStatus::AccountStatusActive as i32),
            health: Some(v1::AccountHealth::Healthy as i32),
            ..Default::default()
        });
        let account = AccountMeta {
            pool_key: POOL.into(),
            aimd_window: 8,
            aimd_capacity: 8,
            ..Default::default()
        };
        tx.internal().accounts.insert(ACCOUNT.into(), account);
        tx.sql
            .execute(
                "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind, priority, enabled,
                   refresh_owner, home_path, generation, created_at_ms, updated_at_ms)
                 VALUES (?1, 'codex', ?1, 'local', 1, 1, 'local_harness', '/home/x', 1, 0, 0)",
                params![ACCOUNT],
            )
            .expect("source");
        body(tx)
    })
    .expect("ledger")
    .expect("accepted");
}

fn request(policy: v1::WorktreePolicy, goal: &str) -> v1::CreateMissionRequest {
    v1::CreateMissionRequest {
        meta: Some(v1::CommandMeta {
            target: Some(v1::Target {
                environment_id: "env".into(),
                project_id: Some(PROJECT.into()),
                ..Default::default()
            }),
            ..Default::default()
        }),
        goal: goal.into(),
        title: Some("Title".into()),
        runtime_mode: Some(v1::RuntimeMode::ApprovalRequired as i32),
        interaction_mode: Some(v1::InteractionMode::Default as i32),
        worktree_policy: Some(policy as i32),
        initial_route: Some(route()),
        ..Default::default()
    }
}

/// Creates the mission; its id and its root's.
fn create(tx: &mut Tx, request: &v1::CreateMissionRequest) -> Result<(String, String), Rejection> {
    let mission_id = create_mission(tx, request)?.result.expect("mission").id;
    let mission = tx.get::<v1::Mission>(&mission_id).expect("mission");
    let root_id = mission.root_id.clone();
    Ok((mission_id, root_id))
}

fn checkout(tx: &Tx, root_id: &str) -> Option<AgentCheckout> {
    tx.internal_ref().agents[root_id].checkout.clone()
}

#[test]
fn the_mission_keeps_its_policy_and_only_an_isolated_root_gets_a_worktree() {
    for (policy, isolated) in [
        (v1::WorktreePolicy::SharedCheckout, false),
        (v1::WorktreePolicy::IsolatedPerLane, true),
    ] {
        world(|tx| {
            let (mission_id, root_id) = create(tx, &request(policy, ""))?;
            let stored = tx.internal_ref().missions[&mission_id].worktree_policy;
            assert_eq!(stored, Some(policy as i32));
            let expected = isolated.then(|| AgentCheckout {
                state: CheckoutState::Provisioning,
                origin: CheckoutOrigin::ProjectHead,
                ..Default::default()
            });
            assert_eq!(checkout(tx, &root_id), expected, "{policy:?}");
            Ok(())
        });
    }
}

#[test]
fn the_goal_of_an_isolated_mission_waits_for_the_roots_worktree() {
    for (policy, isolated) in [
        (v1::WorktreePolicy::SharedCheckout, false),
        (v1::WorktreePolicy::IsolatedPerLane, true),
    ] {
        world(|tx| {
            let (_, root_id) = create(tx, &request(policy, "Build it"))?;
            // Writes the staged Send to its table, as the commit would.
            tx.savepoint(|_| Ok::<_, DaemonError>(()))
                .expect("savepoint")
                .expect("flushed");
            let send: String = tx
                .sql
                .query_row(
                    "SELECT intent_key FROM outbox WHERE kind = ?1 AND target_id = ?2 AND state = 'pending'",
                    params![OUTBOX_KIND_SEND, root_id],
                    |row| row.get(0),
                )
                .expect("the goal's Send");
            let claimed = claim_intent(tx, &send, true)?;
            let waits = matches!(claimed, IntentClaim::Blocked(DispatchBlock::FenceMoved));
            assert_eq!(waits, isolated, "{policy:?}");
            if isolated {
                let state = checkout(tx, &root_id).expect("checkout").state;
                assert_eq!(state, CheckoutState::Provisioning);
            }
            Ok(())
        });
    }
}

#[test]
fn a_refused_admission_writes_nothing() {
    world(|tx| {
        let before = tx.internal_ref().sequence;
        let refusal = issue(v1::IssueCode::GateBlocked).with_reason("use a shared mission");
        let admitted = AdmittedMission {
            refusal: Some(refusal.clone()),
            ..Default::default()
        };
        let asked = request(v1::WorktreePolicy::IsolatedPerLane, "Build it");
        let refused = create_mission_admitted(tx, &asked, admitted).expect_err("refused");
        assert_eq!(refused, refusal);
        assert_eq!(tx.internal_ref().sequence, before);
        assert!(tx.internal_ref().missions.is_empty() && tx.internal_ref().agents.is_empty());
        assert!(tx.rows::<v1::Mission>().is_empty() && tx.rows::<v1::Agent>().is_empty());

        create_mission_admitted(tx, &asked, AdmittedMission::default())?;
        assert_eq!(tx.rows::<v1::Mission>().len(), 1);
        Ok(())
    });
}

#[test]
fn the_goal_is_recorded_as_the_owners_words_only_when_the_owner_sends_it() {
    static OWNER: ActorKind = ActorKind::Owner;
    for (sender, recorded) in [(Some(&OWNER), 1), (None, 0)] {
        world(|tx| {
            tx.sender = sender;
            let goal = "build the login page";
            let (mission_id, _) = create(tx, &request(v1::WorktreePolicy::SharedCheckout, goal))?;
            let count = "SELECT COUNT(*) FROM asked_messages WHERE mission_id = ?1 AND body = ?2";
            let rows = tx
                .sql
                .query_row(count, params![mission_id, goal], |row| row.get::<_, i64>(0));
            assert_eq!(rows.expect("count"), recorded);
            Ok(())
        });
    }
}
