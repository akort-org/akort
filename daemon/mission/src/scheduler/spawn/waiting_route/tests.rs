//! A spawn and its wait for an account, on one account that is busy until a test frees it.

use chrono::{TimeZone, Utc};
use rusqlite::params;

use super::*;
use crate::mission::start_gate::{Start, StartWait, start_waits};
use crate::mission::{blockers, delivery};
use crate::outbox::OUTBOX_KIND_SEND;
use crate::routing::governance::put_policy;
use crate::scheduler::spawn::spawn;
use crate::scheduler::{ExhaustedSources, waiting_on_account};
use crate::state::{
    AccountMeta, AgentHold, AgentMeta, DaemonState, HoldReason, MissionMeta, agent_state,
};
use crate::storage::run_detached;

const ACCOUNT: &str = "acct";
const PARENT: &str = "parent";
const POOL: &str = "pool";
const ROLE: &str = "worker";
const POLICY_MODEL: &str = "policy-model";
const POOL_MODEL: &str = "pool-model";

fn route(model: &str) -> v1::RouteTarget {
    v1::RouteTarget {
        harness_key: "codex".into(),
        model_key: model.into(),
        pool_key: POOL.into(),
        execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
        ..Default::default()
    }
}

fn remote_route() -> v1::RouteTarget {
    v1::RouteTarget {
        environment_id: "other-host".into(),
        execution_mode: Some(v1::RouteExecutionMode::RemoteInferenceLocalExecution as i32),
        ..route("remote-model")
    }
}

fn put_role_policy(tx: &mut Tx, primary: v1::RouteTarget) {
    tx.put(v1::FallbackPolicy {
        r#ref: Some(tx.make_ref("policies", "policy-worker", 1)),
        scope: Some(v1::fallback_policy::Scope::RoleKey(ROLE.into())),
        primary: Some(primary),
        ..Default::default()
    });
}

/// A live mission with an idle parent, one busy account of [`POOL`], and a policy for [`ROLE`].
fn seed(tx: &mut Tx) {
    let mission = MissionMeta {
        owner_environment_id: "env".into(),
        ..Default::default()
    };
    tx.internal().missions.insert("m1".into(), mission);
    tx.put(v1::Mission {
        r#ref: Some(tx.make_ref("missions", "m1", 1)),
        root_id: PARENT.into(),
        pause_phase: Some(v1::PausePhase::Live as i32),
        ..Default::default()
    });
    tx.put(v1::Agent {
        r#ref: Some(tx.make_ref("agents", PARENT, 1)),
        thread_id: "thread-parent".into(),
        role_key: "coordinator".into(),
        state: Some(AgentState::Waiting as i32),
        ..Default::default()
    });
    let meta = AgentMeta {
        mission_id: "m1".into(),
        turn_settled: true,
        ..Default::default()
    };
    tx.internal().agents.insert(PARENT.into(), meta);
    tx.put(v1::Account {
        r#ref: Some(tx.make_ref("accounts", ACCOUNT, 1)),
        harness_key: "codex".into(),
        status: Some(v1::AccountLifecycleStatus::AccountStatusActive as i32),
        health: Some(v1::AccountHealth::Healthy as i32),
        ..Default::default()
    });
    let account = AccountMeta {
        pool_key: POOL.into(),
        aimd_window: 1,
        aimd_capacity: 8,
        retry_after_until_ms: Some(i64::MAX),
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
    tx.put(v1::Pool {
        r#ref: Some(tx.make_ref("pools", POOL, 1)),
        pool_key: POOL.into(),
        harness_key: "codex".into(),
        ..Default::default()
    });
    tx.put(v1::Model {
        r#ref: Some(tx.make_ref("models", "codex:pool-model", 1)),
        harness_key: "codex".into(),
        model_key: POOL_MODEL.into(),
        ..Default::default()
    });
    put_role_policy(tx, route(POLICY_MODEL));
}

fn world(body: impl FnOnce(&mut Tx)) {
    let now = Utc.timestamp_opt(0, 0).unwrap();
    run_detached(&mut DaemonState::default(), "env", now, |tx| {
        seed(tx);
        body(tx);
        Ok(())
    })
    .expect("ledger")
    .expect("accepted");
}

fn request(role: &str, task: Option<&str>) -> v1::SpawnRequest {
    v1::SpawnRequest {
        meta: Some(v1::CommandMeta {
            target: Some(v1::Target {
                environment_id: "env".into(),
                mission_id: Some("m1".into()),
                ..Default::default()
            }),
            ..Default::default()
        }),
        parent_id: PARENT.into(),
        role_key: role.into(),
        action: Some(v1::SpawnAction::Research as i32),
        task_text: task.map(str::to_owned),
        ..Default::default()
    }
}

fn spawned(tx: &mut Tx, request: &v1::SpawnRequest) -> String {
    spawn(tx, request).expect("spawn").result.expect("child").id
}

/// A child of [`ROLE`], routed by its policy.
fn child(tx: &mut Tx, task: Option<&str>) -> String {
    spawned(tx, &request(ROLE, task))
}

/// A child without a policy, spawned on the pool itself.
fn pool_child(tx: &mut Tx, task: Option<&str>) -> String {
    let mut request = request("helper", task);
    request.route_ref = Some(tx.make_ref("pool", POOL, 1));
    spawned(tx, &request)
}

/// The account admits `launches` at a time from now on, and whoever waits for it is retried.
fn free(tx: &mut Tx, launches: u32) {
    let meta = tx.internal().accounts.get_mut(ACCOUNT).expect("account");
    meta.retry_after_until_ms = None;
    meta.aimd_window = launches;
    blockers::account_usable_again(tx, ACCOUNT);
}

fn state(tx: &Tx, agent_id: &str) -> Option<AgentState> {
    agent_state(tx.get::<v1::Agent>(agent_id).expect("agent"))
}

fn meta<'t>(tx: &'t Tx, agent_id: &str) -> &'t AgentMeta {
    &tx.internal_ref().agents[agent_id]
}

fn model(tx: &Tx, agent_id: &str) -> Option<String> {
    let pin = tx.get::<v1::Pin>(agent_id)?;
    pin.route.as_ref().map(|route| route.model_key.clone())
}

/// An account event retries each waiter in a savepoint, which already writes the staged Send to the outbox.
fn sent(tx: &Tx, agent_id: &str) -> bool {
    let sql = "SELECT EXISTS(SELECT 1 FROM outbox WHERE kind = ?1 AND target_kind = 'agents' AND target_id = ?2)";
    let written: bool = tx
        .sql
        .query_row(sql, params![OUTBOX_KIND_SEND, agent_id], |row| row.get(0))
        .expect("outbox");
    written || tx.has_staged_outbox_for(("agents", agent_id), &[OUTBOX_KIND_SEND])
}

fn assert_waits(tx: &Tx, agent_id: &str) {
    assert_eq!(state(tx, agent_id), Some(AgentState::Queued));
    assert!(meta(tx, agent_id).spawn_route.is_some());
    assert_eq!(model(tx, agent_id), None);
    assert!(!sent(tx, agent_id));
}

fn stop(tx: &mut Tx, agent_id: &str) {
    tx.internal()
        .agents
        .get_mut(agent_id)
        .expect("meta")
        .explicit_stop = true;
    completion::finish(tx, agent_id, AgentState::Stopped, None).expect("stop");
}

fn lift_stop(tx: &mut Tx, agent_id: &str) {
    tx.internal()
        .agents
        .get_mut(agent_id)
        .expect("meta")
        .explicit_stop = false;
    set_agent_state(tx, agent_id, AgentState::Queued).expect("resume");
}

fn set_phase(tx: &mut Tx, phase: v1::PausePhase) {
    let mut mission = tx.get::<v1::Mission>("m1").cloned().expect("mission");
    mission.pause_phase = Some(phase as i32);
    tx.put(mission);
}

fn use_up_quota(tx: &mut Tx) {
    tx.put(v1::QuotaWindow {
        r#ref: Some(tx.make_ref("quotas", "q1", 1)),
        account_key: ACCOUNT.into(),
        used_fraction: 1.0,
        ..Default::default()
    });
}

fn reason(rejection: &Rejection) -> &str {
    let provider = rejection.issue().provider.as_ref().expect("a reason");
    &provider.reason_code
}

#[test]
fn a_pinned_child_starts_its_task_in_the_spawn_itself() {
    world(|tx| {
        free(tx, 8);
        let busy = child(tx, Some("work"));
        assert_eq!(state(tx, &busy), Some(AgentState::Running));
        assert!(sent(tx, &busy));
        let idle = child(tx, None);
        assert_eq!(state(tx, &idle), Some(AgentState::Waiting));
        assert!(!sent(tx, &idle));
        for id in [&busy, &idle] {
            assert_eq!(model(tx, id).as_deref(), Some(POLICY_MODEL));
            assert!(meta(tx, id).turn_settled && meta(tx, id).spawn_route.is_none());
        }
    });
}

/// T2. The second spawn gets the lower ordinal, so the order of ids cannot pass for the order of ordinals.
#[test]
fn waiters_start_one_by_one_in_ordinal_order() {
    world(|tx| {
        let later = child(tx, Some("later"));
        let sooner = child(tx, Some("sooner"));
        assert_waits(tx, &later);
        assert_waits(tx, &sooner);
        let gate = start_waits(tx, &later, Start::NextTurn).expect("gate");
        assert_eq!(gate, Some(StartWait::Capacity));
        tx.internal().agents.get_mut(&later).expect("meta").ordinal = 200;
        tx.internal().agents.get_mut(&sooner).expect("meta").ordinal = 100;

        free(tx, 1);
        assert_eq!(state(tx, &sooner), Some(AgentState::Running));
        assert!(sent(tx, &sooner));
        assert_waits(tx, &later);

        free(tx, 2);
        assert_eq!(state(tx, &later), Some(AgentState::Running));
        assert!(sent(tx, &later));
    });
}

/// T35.
#[test]
fn a_waiter_without_a_task_gets_its_pin_and_idles() {
    world(|tx| {
        let id = child(tx, None);
        assert_waits(tx, &id);
        free(tx, 1);
        assert_eq!(state(tx, &id), Some(AgentState::Waiting));
        assert_eq!(model(tx, &id).as_deref(), Some(POLICY_MODEL));
        assert!(meta(tx, &id).spawn_route.is_none() && !sent(tx, &id));
    });
}

/// T3.
#[test]
fn a_waiter_that_needs_approval_parks_and_a_denied_one_is_never_routed() {
    world(|tx| {
        put_policy(tx.sql, ROLE, POLICY_MODEL, true, None, 0).expect("policy");
        let id = child(tx, Some("work"));
        assert_waits(tx, &id);
        free(tx, 8);
        assert_eq!(state(tx, &id), Some(AgentState::NeedsYou));
        assert!(meta(tx, &id).spawn_route.is_none() && meta(tx, &id).pending_route.is_some());
        assert_eq!(tx.rows::<v1::OwnerRequest>().len(), 1);
        assert!(model(tx, &id).is_none() && !sent(tx, &id));

        // What a denial leaves behind when the policy has no other model.
        tx.internal()
            .agents
            .get_mut(&id)
            .expect("meta")
            .pending_route = None;
        let card = tx.rows::<v1::OwnerRequest>().keys().next().cloned();
        tx.remove::<v1::OwnerRequest>(&card.expect("card"));
        set_agent_state(tx, &id, AgentState::Queued).expect("denied");
        free(tx, 8);
        assert!(model(tx, &id).is_none() && !sent(tx, &id));
        let gate = start_waits(tx, &id, Start::NextTurn).expect("gate");
        assert!(matches!(gate, Some(StartWait::NoRoute { .. })), "{gate:?}");
    });
}

type Untouched = (Option<v1::Pin>, AgentMeta, Option<v1::Agent>, usize);

fn untouched(tx: &Tx, agent_id: &str) -> Untouched {
    (
        tx.get::<v1::Pin>(agent_id).cloned(),
        meta(tx, agent_id).clone(),
        tx.get::<v1::Agent>(agent_id).cloned(),
        tx.rows::<v1::OwnerRequest>().len(),
    )
}

/// T50 (a) and (b).
#[test]
fn a_fenced_waiter_is_left_alone_and_later_starts_on_its_own_route() {
    for paused in [false, true] {
        for task in [None, Some("work")] {
            world(|tx| {
                let id = pool_child(tx, task);
                assert_waits(tx, &id);
                match paused {
                    true => set_phase(tx, v1::PausePhase::Paused),
                    false => stop(tx, &id),
                }
                let before = untouched(tx, &id);
                free(tx, 8);
                assert!(!delivery::start_queued_work(tx, &id).expect("start"));
                let direct = route_waiting_spawn(tx, &id).expect("route");
                assert!(matches!(direct, SendRoute::Pending));
                assert_eq!(untouched(tx, &id), before, "paused={paused} {task:?}");

                match paused {
                    true => set_phase(tx, v1::PausePhase::Live),
                    false => lift_stop(tx, &id),
                }
                free(tx, 8);
                assert_eq!(model(tx, &id).as_deref(), Some(POOL_MODEL));
                assert_eq!(sent(tx, &id), task.is_some());
            });
        }
    }
}

/// The policy's own route stops being valid on this host, so its fallback has no failover to stand in for.
fn leave_only_a_fallback(tx: &mut Tx) {
    let foreign = v1::RouteTarget {
        environment_id: "other-host".into(),
        ..route(POLICY_MODEL)
    };
    put_role_policy(tx, foreign);
    let mut policy = tx
        .get::<v1::FallbackPolicy>("policy-worker")
        .cloned()
        .expect("policy");
    policy.chain = Some(v1::FallbackChain {
        r#ref: Some(tx.make_ref("chains", "chain", 1)),
        entry_count: 1,
    });
    policy.trigger = Some(v1::FallbackTrigger {
        on_macro_quota: true,
        ..Default::default()
    });
    tx.put(policy);
    tx.put(v1::FallbackEntry {
        r#ref: Some(tx.make_ref("fallback_entries", "chain/1", 1)),
        ordinal: 1,
        route: Some(route("fallback-model")),
        trigger_override: None,
    });
}

/// T50 (c).
#[test]
fn a_refused_waiter_fails_once_and_only_after_its_stop_is_lifted() {
    world(|tx| {
        let id = child(tx, Some("work"));
        stop(tx, &id);
        leave_only_a_fallback(tx);
        let before = untouched(tx, &id);
        free(tx, 8);
        assert_eq!(untouched(tx, &id), before);

        lift_stop(tx, &id);
        let refused = route_waiting_spawn(tx, &id).expect("route");
        let SendRoute::Missing(why) = refused else {
            panic!("governance refuses the route");
        };
        assert!(why.contains("only run as a fallback"), "{why}");
        assert_eq!(state(tx, &id), Some(AgentState::Failed));
        assert!(meta(tx, &id).spawn_route.is_none());
        let failed = untouched(tx, &id);
        free(tx, 8);
        assert_eq!(untouched(tx, &id), failed, "it fails once");
    });
}

/// A used-up quota comes back, so it is no reason to end the child.
#[test]
fn a_waiter_whose_account_has_no_quota_left_keeps_waiting() {
    world(|tx| {
        let id = child(tx, Some("work"));
        use_up_quota(tx);
        free(tx, 8);
        let waits = route_waiting_spawn(tx, &id).expect("route");
        assert!(matches!(waits, SendRoute::Missing(_)));
        assert_waits(tx, &id);
    });
}

#[test]
fn only_a_missing_account_exhausts_a_route_source() {
    world(|tx| {
        let first = child(tx, None);
        let same = child(tx, None);
        let other = pool_child(tx, None);
        let mut exhausted = ExhaustedSources::default();
        assert!(!exhausted.covers(tx, &same));

        stop(tx, &first);
        exhausted.note(tx, &first);
        assert!(!exhausted.covers(tx, &same), "a fence is the agent's own");
        exhausted.note(tx, PARENT);
        assert!(!exhausted.covers(tx, PARENT), "it has no spawn route");

        lift_stop(tx, &first);
        exhausted.note(tx, &first);
        assert!(exhausted.covers(tx, &same));
        assert!(!exhausted.covers(tx, &other), "another source");
    });
}

/// A credential hold waits for any account whatever state its agent is left in.
#[test]
fn waiters_are_listed_oldest_first_without_the_fenced_ones() {
    world(|tx| {
        let waiter = child(tx, None);
        let stopped = child(tx, Some("work"));
        stop(tx, &stopped);
        let mut held = Vec::new();
        for held_state in [
            AgentState::NeedsYou,
            AgentState::Queued,
            AgentState::Waiting,
        ] {
            let id = child(tx, None);
            let reason = HoldReason::Credential {
                account: "rejected".into(),
            };
            let meta = tx.internal().agents.get_mut(&id).expect("meta");
            meta.spawn_route = None;
            meta.hold = Some(AgentHold {
                reason,
                since_ms: 0,
            });
            set_agent_state(tx, &id, held_state).expect("state");
            held.push(id);
        }
        let expected = [&held[2], &held[1], &held[0], &waiter];
        for (ordinal, id) in (100..).zip(expected) {
            tx.internal().agents.get_mut(id).expect("meta").ordinal = ordinal;
        }
        let listed = waiting_on_account(tx, ACCOUNT);
        assert_eq!(listed.iter().collect::<Vec<_>>(), expected);
    });
}

/// A3 on the spawn path.
#[test]
fn a_spawn_on_a_linked_host_is_refused_and_writes_nothing() {
    world(|tx| {
        free(tx, 8);
        put_role_policy(tx, remote_route());
        let agents = tx.rows::<v1::Agent>().len();
        let refused = spawn(tx, &request(ROLE, Some("work"))).expect_err("refused");
        assert_eq!(refused.code(), Some(IssueCode::GateBlocked));
        assert_eq!(
            reason(&refused),
            "models on a linked host cannot be used yet"
        );

        // The same for the route a child would inherit.
        tx.put(v1::Pin {
            r#ref: Some(tx.make_ref("pins", PARENT, 1)),
            agent_id: PARENT.into(),
            route: Some(remote_route()),
            account_key: ACCOUNT.into(),
            generation: 1,
            ..Default::default()
        });
        let refused = spawn(tx, &request("helper", Some("work"))).expect_err("refused");
        assert_eq!(
            reason(&refused),
            "models on a linked host cannot be used yet"
        );
        assert_eq!(tx.rows::<v1::Agent>().len(), agents);
        assert!(tx.internal_ref().inference_reservations.is_empty());
    });
}

#[test]
fn an_ended_or_stopping_parent_cannot_spawn() {
    for (ended, stopping) in [
        (Some(AgentState::Stopped), false),
        (Some(AgentState::Failed), false),
        (None, true),
    ] {
        world(|tx| {
            free(tx, 8);
            if let Some(ended) = ended {
                completion::finish(tx, PARENT, ended, None).expect("end");
            }
            let parent = tx.internal().agents.get_mut(PARENT).expect("meta");
            parent.explicit_stop = stopping;
            let refused = spawn(tx, &request(ROLE, None)).expect_err("refused");
            assert_eq!(refused.code(), Some(IssueCode::GateBlocked));
            assert!(reason(&refused).starts_with("the parent agent"));
        });
    }
}

mod reopened_parent;
