//! `end_holder`: the three cases of a lease, and who comes next.

use super::super::super::{release_lease, revocation::Fence};
use super::*;

/// `holder` (the agent `a` or its `lane`) holds the gpu, and the live agent `next` waits for it.
fn held_by(holder: &str) -> DaemonState {
    let mut state = DaemonState::default();
    run(&mut state, |tx| {
        put_agent(tx, "a", AgentState::Running);
        put_agent(tx, "next", AgentState::Running);
        put_lane(tx, "lane", "a");
        put_process(tx, &session_row("a"), "a");
        acquire(tx, holder, None)?;
        acquire(tx, "next", None)
    });
    assert_eq!(waiting(&state), ["next"]);
    state
}

/// `holder` holds the gpu; `lane` of the agent `a` waits in `phase`, then the agent `live`.
fn lane_waits(phase: Option<i32>) -> DaemonState {
    let mut state = DaemonState::default();
    run(&mut state, |tx| {
        for agent in ["holder", "a", "live"] {
            put_agent(tx, agent, AgentState::Running);
        }
        put_lane(tx, "lane", "a");
        acquire(tx, "holder", None)?;
        acquire(tx, "lane", phase)?;
        acquire(tx, "live", None)
    });
    assert_eq!(waiting(&state), ["lane", "live"]);
    state
}

fn end(state: &mut DaemonState, agent: &str, ended: AgentState) {
    run(state, |tx| {
        put_agent(tx, agent, ended);
        end_holder(tx, agent)
    });
}

#[test]
fn a_done_agent_gives_its_lease_back_and_keeps_its_warm_session() {
    for holder in ["a", "lane"] {
        let mut state = held_by(holder);
        end(&mut state, "a", AgentState::Done);
        assert!(lease_of(&state, holder).is_none(), "{holder}");
        assert!(lease_of(&state, "next").is_some_and(|lease| !is_revoking(&lease)));
        assert!(state.get::<v1::OwnedProcess>(&session_row("a")).is_some());
    }
}

#[test]
fn a_done_agent_with_another_process_is_revoked() {
    let mut state = held_by("a");
    let before = lease_of(&state, "a").expect("lease");
    run(&mut state, |tx| {
        put_process(tx, "background", "a");
        put_agent(tx, "a", AgentState::Done);
        end_holder(tx, "a")?;
        let lease = lease_of(tx.state(), "a").expect("held until it is free");
        assert!(is_revoking(&lease) && lease.fence > before.fence);
        assert!(attempt_staged(tx, &lease));
        Ok(())
    });
    assert_eq!(waiting(&state), ["next"], "no grant before it is free");
    free(&mut state, "a");
    assert!(lease_of(&state, "next").is_some());
}

#[test]
fn a_failed_or_stopped_agent_is_revoked_even_with_only_its_session() {
    for ended in [AgentState::Failed, AgentState::Stopped] {
        for holder in ["a", "lane"] {
            let mut state = held_by(holder);
            end(&mut state, "a", ended);
            let lease = lease_of(&state, holder).expect("lease");
            assert!(is_revoking(&lease), "{ended:?} {holder}");
            assert_eq!(waiting(&state), ["next"]);
        }
    }
}

#[test]
fn a_lease_already_revoking_is_rearmed_only_without_a_live_attempt() {
    let mut state = held_by("a");
    end(&mut state, "a", AgentState::Stopped);
    let lease = lease_of(&state, "a").expect("lease");
    for (attempt, rearmed) in [("pending", false), ("claimed", false), ("done", true)] {
        run(&mut state, |tx| {
            let fence = Fence {
                lease_id: ref_id(&lease.r#ref),
                fence: lease.fence,
                holder_id: "a".into(),
                ..Default::default()
            };
            let body = serde_json::to_vec(&fence).expect("payload");
            tx.sql
                .execute(
                    "INSERT INTO outbox (intent_key, kind, target_kind, target_id, payload, state, created_cursor)
                     VALUES (?1, ?2, 'leases', ?3, ?4, ?5, 0)",
                    params![
                        fence.intent_key(),
                        KIND_LEASE_REVOCATION,
                        fence.lease_id,
                        body,
                        attempt
                    ],
                )
                .expect("attempt row");
            end_holder(tx, "a")?;
            assert_eq!(attempt_staged(tx, &lease), rearmed, "{attempt}");
            Ok(())
        });
        assert_eq!(lease_of(&state, "a"), Some(lease.clone()), "same fence");
    }
}

#[test]
fn ending_a_holder_of_nothing_or_a_live_one_changes_nothing() {
    let mut state = held_by("a");
    run(&mut state, |tx| {
        put_agent(tx, "idle", AgentState::Stopped);
        Ok(())
    });
    let leases = state.rows::<v1::Lease>().clone();
    let waiters = state.rows::<v1::Waiter>().clone();
    for agent in ["idle", "a", "next", "unknown"] {
        run(&mut state, |tx| end_holder(tx, agent));
        run(&mut state, |tx| end_holder(tx, agent));
    }
    assert_eq!(state.rows::<v1::Lease>(), &leases);
    assert_eq!(state.rows::<v1::Waiter>(), &waiters);
}

#[test]
fn t51_an_ended_implementers_build_waiter_never_comes_before_a_live_one() {
    for ended in ENDED {
        let mut state = lane_waits(BUILD);
        end(&mut state, "a", ended);
        assert_eq!(waiting(&state), ["live"], "{ended:?}");
        end(&mut state, "holder", AgentState::Stopped);
        assert_eq!(waiting(&state), ["live"], "the revocation has not ended");
        free(&mut state, "holder");
        assert!(lease_of(&state, "live").is_some());
        assert_eq!(refusal(&mut state, "lane", BUILD), LANE_ENDED_REASON);
    }
}

#[test]
fn t51_a_verify_or_gate_waiter_keeps_its_place_after_its_implementer_ended() {
    for phase in [VERIFY, GATE] {
        let mut state = lane_waits(phase);
        end(&mut state, "a", AgentState::Stopped);
        assert_eq!(waiting(&state), ["lane", "live"]);
        end(&mut state, "holder", AgentState::Done);
        assert_eq!(
            lease_of(&state, "lane").and_then(|lease| lease.phase),
            phase
        );
        assert_eq!(waiting(&state), ["live"]);
    }
}

#[test]
fn a_promotion_alone_skips_a_waiter_whose_holder_ended() {
    let mut state = held_by("a");
    let lease = lease_of(&state, "a").expect("lease");
    run(&mut state, |tx| {
        put_agent(tx, "last", AgentState::Running);
        acquire(tx, "last", None)?;
        put_agent(tx, "next", AgentState::Failed);
        let request = v1::ReleaseLeaseRequest {
            lease_id: ref_id(&lease.r#ref),
            fence: lease.fence,
            ..Default::default()
        };
        release_lease(tx, &request)
    });
    assert!(lease_of(&state, "next").is_none());
    assert!(lease_of(&state, "last").is_some());
    assert!(waiting(&state).is_empty());
}
