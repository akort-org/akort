//! Who may hold a lease, and how the leases and waiters of an ended holder end.

use chrono::{TimeZone, Utc};

use super::super::{acquire_lease, revocation::settle_revocation};
use super::*;
use crate::outbox::KIND_LEASE_REVOCATION;
use crate::storage::{Decision, run_detached};

mod ending;
mod sweep;

const ENV: &str = "env";
const GPU: &str = "gpu";
const BUILD: Option<i32> = Some(LeasePhase::Build as i32);
const VERIFY: Option<i32> = Some(LeasePhase::Verify as i32);
const GATE: Option<i32> = Some(LeasePhase::Gate as i32);
const ENDED: [AgentState; 3] = [AgentState::Done, AgentState::Failed, AgentState::Stopped];

/// Every call runs on a fresh, empty ledger; only `state` carries over.
fn run<R>(state: &mut DaemonState, decide: impl FnOnce(&mut Tx) -> Result<R, Rejection>) -> R {
    try_run(state, decide).expect("accepted")
}

fn try_run<R>(
    state: &mut DaemonState,
    decide: impl FnOnce(&mut Tx) -> Result<R, Rejection>,
) -> Result<R, Rejection> {
    let now = Utc.timestamp_opt(0, 0).unwrap();
    run_detached(state, ENV, now, decide).expect("ledger")
}

fn put_agent(tx: &mut Tx, id: &str, state: AgentState) {
    tx.put(v1::Agent {
        r#ref: Some(tx.make_ref("agents", id, 1)),
        state: Some(state as i32),
        ..Default::default()
    });
}

fn put_lane(tx: &mut Tx, id: &str, owner: &str) {
    tx.put(v1::PlanNode {
        id: id.into(),
        owner: owner.into(),
        ..Default::default()
    });
}

fn put_process(tx: &mut Tx, id: &str, agent_id: &str) {
    tx.put(v1::OwnedProcess {
        r#ref: Some(tx.make_ref("processes", id, 1)),
        environment_id: ENV.into(),
        agent_id: agent_id.into(),
        pid: 900_001,
        start_identity: "procfs:boot:1".into(),
        ..Default::default()
    });
}

fn session_row(agent_id: &str) -> String {
    format!("{SESSION_PROCESS_PREFIX}{agent_id}:claude:p:a")
}

fn put_dispatch(tx: &Tx, id: &str, state: &str) {
    tx.sql
        .execute(
            "INSERT INTO dispatch_worktrees (dispatch_id, repo_id, trust_profile, slot_id, origin_env_id, lease_expires_at, state, last_contact_ms)
             VALUES (?1, 'r', 't', 's', 'env-b', 0, ?2, 0)",
            params![id, state],
        )
        .expect("dispatch row");
}

fn acquire(tx: &mut Tx, holder: &str, phase: Option<i32>) -> Decision {
    let request = v1::AcquireLeaseRequest {
        resource_key: GPU.into(),
        holder_id: holder.into(),
        slots: 1,
        phase,
        ..Default::default()
    };
    acquire_lease(tx, &request)
}

fn refusal(state: &mut DaemonState, holder: &str, phase: Option<i32>) -> String {
    let refused = try_run(state, |tx| acquire(tx, holder, phase)).expect_err("refused");
    assert_eq!(refused.code(), Some(IssueCode::GateBlocked));
    let provider = refused.issue().provider.as_ref();
    provider.expect("a refusal says why").reason_code.clone()
}

/// `holder`'s only lease.
fn lease_of(state: &DaemonState, holder: &str) -> Option<v1::Lease> {
    let mut leases = state.rows::<v1::Lease>().values();
    leases.find(|lease| lease.holder_id == holder).cloned()
}

fn waiting(state: &DaemonState) -> Vec<String> {
    let mut waiters: Vec<&v1::Waiter> = state.rows::<v1::Waiter>().values().collect();
    waiters.sort_by_key(|waiter| waiter.position);
    waiters.iter().map(|w| w.holder_id.clone()).collect()
}

/// Whether this transaction staged a revocation attempt for `lease`.
fn attempt_staged(tx: &Tx, lease: &v1::Lease) -> bool {
    let lease_id = ref_id(&lease.r#ref);
    tx.has_staged_outbox_for(("leases", lease_id.as_str()), &[KIND_LEASE_REVOCATION])
}

/// What the worker or the Owner does once a revoked lease is free.
fn free(state: &mut DaemonState, holder: &str) {
    let lease = lease_of(state, holder).expect("revoking lease");
    run(state, |tx| {
        settle_revocation(tx, &ref_id(&lease.r#ref), lease.fence)
    });
}

#[test]
fn an_agent_that_ended_or_is_stopping_is_refused_with_the_reason() {
    for (state, words) in [
        (AgentState::Done, "has finished"),
        (AgentState::Failed, "has failed"),
        (AgentState::Stopped, "is stopped"),
    ] {
        let mut daemon = DaemonState::default();
        run(&mut daemon, |tx| {
            put_agent(tx, "a", state);
            Ok(())
        });
        let why = refusal(&mut daemon, "a", VERIFY);
        assert!(why.contains(words), "{state:?}: {why}");
        assert!(lease_of(&daemon, "a").is_none() && waiting(&daemon).is_empty());
    }
    let mut daemon = DaemonState::default();
    run(&mut daemon, |tx| {
        put_agent(tx, "a", AgentState::Running);
        tx.internal()
            .agents
            .entry("a".into())
            .or_default()
            .explicit_stop = true;
        Ok(())
    });
    assert!(refusal(&mut daemon, "a", None).contains("being stopped"));
    assert!(refusal(&mut daemon, "nobody", None).contains("nobody"));
}

#[test]
fn a_done_agent_acquires_again_once_a_message_reopened_it() {
    let mut state = DaemonState::default();
    run(&mut state, |tx| {
        put_agent(tx, "a", AgentState::Done);
        Ok(())
    });
    assert!(refusal(&mut state, "a", None).contains("message it first"));
    run(&mut state, |tx| {
        put_agent(tx, "a", AgentState::Waiting);
        acquire(tx, "a", None)
    });
    assert!(lease_of(&state, "a").is_some());
}

#[test]
fn a_lane_builds_only_with_a_live_owner_but_is_verified_without_one() {
    for ended in ENDED {
        let mut state = DaemonState::default();
        run(&mut state, |tx| {
            put_agent(tx, "a", ended);
            put_lane(tx, "lane", "a");
            Ok(())
        });
        for phase in [None, Some(LeasePhase::Unspecified as i32), BUILD] {
            assert_eq!(refusal(&mut state, "lane", phase), LANE_ENDED_REASON);
        }
        for phase in [VERIFY, GATE] {
            assert_eq!(eligible(&state, "lane", phase), Ok(()), "{ended:?}");
        }
    }
    let mut state = DaemonState::default();
    run(&mut state, |tx| {
        put_lane(tx, "free", "");
        put_lane(tx, "orphan", "gone");
        put_lane(tx, "finished", "");
        tx.internal()
            .nodes
            .entry("finished".into())
            .or_default()
            .done = true;
        Ok(())
    });
    assert_eq!(eligible(&state, "free", BUILD), Ok(()));
    assert_eq!(refusal(&mut state, "orphan", BUILD), LANE_ENDED_REASON);
    assert!(refusal(&mut state, "finished", GATE).contains("done"));
}

#[test]
fn an_archived_lane_is_refused_in_every_phase() {
    let mut state = DaemonState::default();
    for phase in [None, VERIFY] {
        let refused = try_run(&mut state, |tx| {
            put_lane(tx, "lane", "");
            tx.sql
                .execute(
                    "INSERT INTO archived_plan_nodes (mission_id, node_id, milestone_id, range_ordinal, final_revision, body, archived_cursor)
                     VALUES ('m', 'lane', 'ms', 0, 1, x'', 1)",
                    [],
                )
                .expect("archive");
            acquire(tx, "lane", phase)
        })
        .expect_err("archived");
        let provider = refused.issue().provider.as_ref().expect("reason");
        assert_eq!(provider.reason_code, "this lane is archived");
    }
}

#[test]
fn a_linked_hosts_dispatch_acquires_only_while_it_runs() {
    let mut state = DaemonState::default();
    run(&mut state, |tx| {
        put_dispatch(tx, "d-live", "running");
        assert_eq!(holder_refusal(tx, "d-live", None)?, None);
        for ended in ENDED_DISPATCH {
            put_dispatch(tx, ended, ended);
            let why = holder_refusal(tx, ended, None)?.expect("ended");
            assert!(why.contains(ended), "{why}");
        }
        acquire(tx, "d-live", None)
    });
    assert!(lease_of(&state, "d-live").is_some());
    assert!(eligible(&state, "d-live", None).is_err());
}
