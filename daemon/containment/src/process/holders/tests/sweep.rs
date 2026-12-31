//! `sweep_holders`: what boot and the maintenance tick clean up.

use super::*;

/// A waiter as an earlier daemon left it, whatever its holder is now.
fn put_waiter(tx: &mut Tx, holder: &str, position: u64) {
    tx.put(v1::Waiter {
        r#ref: Some(tx.make_ref("waiters", &format!("w-{holder}"), 1)),
        environment_id: ENV.into(),
        resource_key: GPU.into(),
        slots: 1,
        holder_id: holder.into(),
        position,
        ..Default::default()
    });
}

fn mark_done(tx: &mut Tx, lane: &str) {
    tx.internal().nodes.entry(lane.into()).or_default().done = true;
}

#[test]
fn t44_boot_removes_dead_waiters_and_rearms_a_lost_revocation() {
    let mut state = DaemonState::default();
    run(&mut state, |tx| {
        put_agent(tx, "holder", AgentState::Running);
        acquire(tx, "holder", None)
    });
    run(&mut state, |tx| {
        put_agent(tx, "holder", AgentState::Stopped);
        end_holder(tx, "holder")?;
        put_agent(tx, "finished", AgentState::Done);
        put_agent(tx, "live", AgentState::Waiting);
        for (position, holder) in [(11, "finished"), (12, "missing"), (13, "live")] {
            put_waiter(tx, holder, position);
        }
        Ok(())
    });
    let revoking = lease_of(&state, "holder").expect("revoking lease");
    run(&mut state, |tx| {
        sweep_holders(tx)?;
        assert!(attempt_staged(tx, &revoking), "its attempt was lost");
        Ok(())
    });
    assert_eq!(waiting(&state), ["live"]);
    assert_eq!(lease_of(&state, "holder"), Some(revoking), "same fence");
    free(&mut state, "holder");
    assert!(lease_of(&state, "live").is_some());
    assert!(refusal(&mut state, "finished", None).contains("message it first"));
}

#[test]
fn a_sweep_grants_free_capacity_to_the_first_live_waiter() {
    let mut state = DaemonState::default();
    run(&mut state, |tx| {
        put_agent(tx, "gone", AgentState::Running);
        acquire(tx, "gone", None)
    });
    let left = ref_id(&lease_of(&state, "gone").expect("lease").r#ref);
    run(&mut state, |tx| {
        tx.remove::<v1::Lease>(&left);
        put_agent(tx, "live", AgentState::Running);
        put_waiter(tx, "missing", 11);
        put_waiter(tx, "live", 12);
        sweep_holders(tx)
    });
    assert!(lease_of(&state, "live").is_some());
    assert!(waiting(&state).is_empty());
}

#[test]
fn a_sweep_leaves_a_live_holder_alone() {
    let mut state = DaemonState::default();
    run(&mut state, |tx| {
        put_agent(tx, "a", AgentState::Running);
        put_process(tx, "background", "a");
        acquire(tx, "a", None)
    });
    let before = lease_of(&state, "a");
    run(&mut state, |tx| sweep_holders(tx));
    assert_eq!(lease_of(&state, "a"), before);
}

#[test]
fn a_done_lane_keeps_its_lease_until_its_live_implementer_ends() {
    for ended in ENDED {
        let mut state = DaemonState::default();
        run(&mut state, |tx| {
            put_agent(tx, "a", AgentState::Running);
            put_lane(tx, "lane", "a");
            put_process(tx, &session_row("a"), "a");
            acquire(tx, "lane", BUILD)
        });
        let held = lease_of(&state, "lane");
        run(&mut state, |tx| {
            mark_done(tx, "lane");
            put_waiter(tx, "lane", 11);
            sweep_holders(tx)
        });
        assert_eq!(lease_of(&state, "lane"), held, "its implementer works on");
        assert!(state.get::<v1::OwnedProcess>(&session_row("a")).is_some());
        assert!(waiting(&state).is_empty(), "a done lane awaits nothing");
        assert!(refusal(&mut state, "lane", BUILD).contains("done"));
        run(&mut state, |tx| {
            put_agent(tx, "a", ended);
            end_holder(tx, "a")
        });
        let left = lease_of(&state, "lane");
        match ended {
            AgentState::Done => assert_eq!(left, None),
            _ => assert!(left.is_some_and(|lease| is_revoking(&lease)), "{ended:?}"),
        }
    }
}

#[test]
fn a_done_lane_without_a_live_owner_is_revoked_at_once() {
    let mut state = DaemonState::default();
    run(&mut state, |tx| {
        put_lane(tx, "lane", "");
        acquire(tx, "lane", BUILD)
    });
    run(&mut state, |tx| {
        mark_done(tx, "lane");
        sweep_holders(tx)
    });
    assert!(lease_of(&state, "lane").is_some_and(|lease| is_revoking(&lease)));
}

#[test]
fn a_dispatch_keeps_its_lease_but_an_ended_one_waits_no_more() {
    let mut state = DaemonState::default();
    run(&mut state, |tx| {
        put_dispatch(tx, "d1", "running");
        acquire(tx, "d1", None)
    });
    let held = lease_of(&state, "d1");
    for dispatch in ["running", "failed"] {
        run(&mut state, |tx| {
            put_dispatch(tx, "d1", dispatch);
            put_dispatch(tx, "d2", "cancelled");
            put_waiter(tx, "d2", 11);
            sweep_holders(tx)
        });
        assert_eq!(lease_of(&state, "d1"), held, "{dispatch}");
        assert!(waiting(&state).is_empty());
    }
}
