//! The folder a spawn records, and when a warm reviewer may keep its own.

use chrono::{TimeZone, Utc};
use rusqlite::params;

use super::*;
use crate::mission::checkout::{ClaimGate, claim_gate};
use crate::outbox::OUTBOX_KIND_SEND;
use crate::state::{
    AccountMeta, AgentCheckout, AgentMeta, CheckoutOrigin, CheckoutState, MissionMeta, NodeMeta,
};
use crate::storage::run_detached;

const MISSION: &str = "m1";
const ROOT: &str = "root";
const LEAD: &str = "lead";
const LANE: &str = "lane";
const ACCOUNT: &str = "acct";
const POOL: &str = "pool";

fn put_agent(tx: &mut Tx, id: &str, role: &str, parent: Option<&str>) {
    tx.put(v1::Agent {
        r#ref: Some(tx.make_ref("agents", id, 1)),
        parent_id: parent.map(str::to_owned),
        thread_id: format!("thread-{id}"),
        role_key: role.into(),
        state: Some(AgentState::Waiting as i32),
        ..Default::default()
    });
    let checkout = AgentCheckout {
        state: CheckoutState::Ready,
        generation: 2,
        path: format!("/work/trees/p1/{id}"),
        cwd: format!("/work/trees/p1/{id}"),
        was_ready: true,
        ..Default::default()
    };
    let meta = AgentMeta {
        mission_id: MISSION.into(),
        turn_settled: true,
        checkout: Some(checkout),
        ..Default::default()
    };
    tx.internal().agents.insert(id.into(), meta);
}

/// A free account that every role used here is routed to.
fn put_routes(tx: &mut Tx) {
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
    for role in ["researcher", "implementer", "reviewer", "spec_reviewer"] {
        tx.put(v1::FallbackPolicy {
            r#ref: Some(tx.make_ref("policies", &format!("policy-{role}"), 1)),
            scope: Some(v1::fallback_policy::Scope::RoleKey(role.into())),
            primary: Some(v1::RouteTarget {
                harness_key: "codex".into(),
                model_key: "policy-model".into(),
                pool_key: POOL.into(),
                execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
                ..Default::default()
            }),
            ..Default::default()
        });
    }
}

/// A live isolated mission: a root and a lead with worktrees, and a lane of the lead.
fn world(body: impl FnOnce(&mut Tx)) {
    let now = Utc.timestamp_opt(0, 0).unwrap();
    run_detached(&mut DaemonState::default(), "env", now, |tx| {
        let mission = MissionMeta {
            owner_environment_id: "env".into(),
            worktree_policy: Some(v1::WorktreePolicy::IsolatedPerLane as i32),
            ..Default::default()
        };
        tx.internal().missions.insert(MISSION.into(), mission);
        tx.put(v1::Mission {
            r#ref: Some(tx.make_ref("missions", MISSION, 1)),
            root_id: ROOT.into(),
            pause_phase: Some(v1::PausePhase::Live as i32),
            ..Default::default()
        });
        put_agent(tx, ROOT, "coordinator", None);
        put_agent(tx, LEAD, "lead", Some(ROOT));
        put_lane(tx, LEAD);
        put_routes(tx);
        body(tx);
        Ok(())
    })
    .expect("ledger")
    .expect("accepted");
}

fn put_lane(tx: &mut Tx, owner: &str) {
    tx.put(v1::PlanNode {
        id: LANE.into(),
        owner: owner.into(),
        kind: Some(v1::PlanNodeKind::Lane as i32),
        ..Default::default()
    });
    let node = NodeMeta {
        mission_id: MISSION.into(),
        ..Default::default()
    };
    tx.internal().nodes.insert(LANE.into(), node);
}

fn request(role: &str, action: v1::SpawnAction) -> v1::SpawnRequest {
    v1::SpawnRequest {
        meta: Some(v1::CommandMeta {
            target: Some(v1::Target {
                environment_id: "env".into(),
                mission_id: Some(MISSION.into()),
                ..Default::default()
            }),
            ..Default::default()
        }),
        parent_id: ROOT.into(),
        role_key: role.into(),
        action: Some(action as i32),
        ..Default::default()
    }
}

fn review(head_sha: &str) -> v1::SpawnRequest {
    v1::SpawnRequest {
        lane_id: LANE.into(),
        head_sha: head_sha.into(),
        ..request("reviewer", v1::SpawnAction::RequestReview)
    }
}

fn spawned(tx: &mut Tx, request: &v1::SpawnRequest) -> String {
    spawn(tx, request).expect("spawn").result.expect("child").id
}

fn meta<'t>(tx: &'t Tx, agent_id: &str) -> &'t AgentMeta {
    &tx.internal_ref().agents[agent_id]
}

fn fail_checkout(tx: &mut Tx, agent_id: &str) {
    let meta = tx.internal().agents.get_mut(agent_id).expect("agent");
    let checkout = meta.checkout.as_mut().expect("checkout");
    checkout.state = CheckoutState::Failed;
    checkout.error = Some("no space".into());
}

fn checkout_state(tx: &Tx, agent_id: &str) -> CheckoutState {
    let checkout = meta(tx, agent_id).checkout.as_ref();
    checkout.expect("checkout").state
}

#[test]
fn a_childs_worktree_is_recorded_before_its_task_can_start() {
    world(|tx| {
        let asked = v1::SpawnRequest {
            task_text: Some("work".into()),
            ..request("implementer", v1::SpawnAction::SpawnLead)
        };
        let child = spawned(tx, &asked);
        let checkout = meta(tx, &child).checkout.clone().expect("checkout");
        assert_eq!(checkout.state, CheckoutState::Provisioning);
        assert_eq!(checkout.origin, CheckoutOrigin::Agent(ROOT.into()));
        assert!(tx.has_staged_outbox_for(("agents", &child), &[OUTBOX_KIND_SEND]));
        assert_eq!(claim_gate(tx, &child).expect("gate"), ClaimGate::Blocked);
    });
}

#[test]
fn a_sharing_child_stores_only_whose_folder_it_uses() {
    world(|tx| {
        let child = spawned(tx, &request("researcher", v1::SpawnAction::Research));
        assert_eq!(meta(tx, &child).checkout, None);
        assert_eq!(meta(tx, &child).checkout_from.as_deref(), Some(ROOT));
    });
}

#[test]
fn a_task_in_a_shared_folder_that_failed_asks_for_the_folder_again() {
    world(|tx| {
        fail_checkout(tx, ROOT);
        spawned(tx, &request("researcher", v1::SpawnAction::Research));
        let idle = checkout_state(tx, ROOT);
        assert_eq!(idle, CheckoutState::Failed, "nothing runs there yet");
        let asked = v1::SpawnRequest {
            task_text: Some("look".into()),
            ..request("researcher", v1::SpawnAction::Research)
        };
        spawned(tx, &asked);
        assert_eq!(checkout_state(tx, ROOT), CheckoutState::Provisioning);
    });
}

#[test]
fn a_spec_review_does_not_take_its_plan_for_a_lane() {
    world(|tx| {
        let asked = v1::SpawnRequest {
            lane_id: LANE.into(),
            ..request("spec_reviewer", v1::SpawnAction::RequestSpecReview)
        };
        let node = v1::PlanNode {
            worktree_ref: Some(tx.make_ref("worktree", "/work/trees/p1/lead", 0)),
            ..tx.get::<v1::PlanNode>(LANE).cloned().expect("node")
        };
        tx.put(node);
        let child = spawned(tx, &asked);
        assert_eq!(meta(tx, &child).checkout_from.as_deref(), Some(ROOT));
    });
}

#[test]
fn a_warm_reviewer_is_reused_only_in_the_folder_of_the_lane() {
    world(|tx| {
        let first = spawned(tx, &review("sha-1"));
        assert_eq!(meta(tx, &first).checkout_from.as_deref(), Some(LEAD));
        assert_eq!(spawned(tx, &review("sha-2")), first, "the same folder");

        put_agent(tx, "next", "lead", Some(ROOT));
        put_lane(tx, "next");
        let second = spawned(tx, &review("sha-3"));
        assert_ne!(second, first, "the lane moved to another folder");
        assert_eq!(meta(tx, &second).checkout_from.as_deref(), Some("next"));
        assert_eq!(meta(tx, &first).review_binding, None);
        let binding = meta(tx, &second).review_binding.as_ref();
        assert_eq!(binding.expect("binding").round, 3);
    });
}

#[test]
fn a_warm_reviewer_without_a_worktree_is_reused_where_none_is_assigned() {
    world(|tx| {
        let policy = Some(v1::WorktreePolicy::SharedCheckout as i32);
        let mission = tx.internal().missions.get_mut(MISSION).expect("mission");
        mission.worktree_policy = policy;
        let first = spawned(tx, &review("sha-1"));
        assert_eq!(meta(tx, &first).checkout_from, None);
        assert_eq!(spawned(tx, &review("sha-2")), first);
    });
}
