//! A `plan_nodes` confirmation releases a lane's lease only while the lane is as the owner saw it.

use chrono::{TimeZone, Utc};

use super::*;
use crate::error::Rejection;
use crate::storage::run_detached;

const LANE: &str = "lane-x";
const LEASE: &str = "lease-1";
const FENCE: u64 = 4;
const SHOWN: u64 = 7;

fn run<R>(
    state: &mut DaemonState,
    decide: impl FnOnce(&mut Tx) -> Result<R, Rejection>,
) -> Result<R, Rejection> {
    let now = Utc.timestamp_opt(0, 0).unwrap();
    run_detached(state, "env", now, decide).expect("ledger")
}

/// `LANE` holds `LEASE` and was last reassigned at `SHOWN`.
fn leased(holder: &str) -> DaemonState {
    let mut state = DaemonState::default();
    run(&mut state, |tx| {
        tx.put(v1::PlanNode {
            id: LANE.into(),
            owner: "agent-a".into(),
            structural_revision: SHOWN,
            ..Default::default()
        });
        tx.put(v1::Lease {
            r#ref: Some(tx.make_ref("leases", LEASE, FENCE)),
            environment_id: "env".into(),
            resource_key: "gpu".into(),
            slots: 1,
            holder_id: holder.into(),
            fence: FENCE,
            state: Some(v1::LeaseState::Active as i32),
            ..Default::default()
        });
        Ok(())
    })
    .expect("seed");
    state
}

fn release(state: &mut DaemonState, kind: &str, id: &str, revision: u64) -> Result<(), Rejection> {
    let request = v1::ForceReleaseRequest {
        lease_id: LEASE.into(),
        fence: FENCE,
        confirmation_ref: Some(v1::Ref {
            kind: kind.into(),
            id: id.into(),
            revision,
            ..Default::default()
        }),
        ..Default::default()
    };
    run(state, |tx| force_release(tx, &request).map(|_| ()))
}

fn assert_refused(state: &mut DaemonState, id: &str, revision: u64, current: u64) {
    let before = state.get::<v1::Lease>(LEASE).cloned();
    let refused = release(state, "plan_nodes", id, revision).expect_err("refused");
    assert_eq!(refused.code(), Some(IssueCode::RevisionConflict));
    assert_eq!(refused.issue().current_revision, Some(current));
    assert_eq!(state.get::<v1::Lease>(LEASE).cloned(), before);
    assert!(state.internal.resources.is_empty(), "no fence was minted");
}

fn revoking(state: &DaemonState) -> bool {
    is_revoking(state.get::<v1::Lease>(LEASE).expect("lease"))
}

#[test]
fn a_lane_reassigned_after_it_was_shown_refuses_and_changes_nothing() {
    let mut state = leased(LANE);
    run(&mut state, |tx| {
        let mut node = tx.get::<v1::PlanNode>(LANE).cloned().expect("lane");
        node.owner = "agent-b".into();
        node.structural_revision += 1;
        tx.put(node);
        Ok(())
    })
    .expect("reassign");
    assert_refused(&mut state, LANE, SHOWN, SHOWN + 1);
    release(&mut state, "plan_nodes", LANE, SHOWN + 1).expect("the lane as it is now");
    assert!(revoking(&state));
}

#[test]
fn a_confirmation_for_another_lane_or_an_agent_holder_refuses() {
    assert_refused(&mut leased(LANE), "lane-y", SHOWN, SHOWN);
    assert_refused(&mut leased("agent-a"), LANE, SHOWN, 0);
    assert_refused(&mut leased("agent-a"), "agent-a", 0, 0);
}

#[test]
fn other_confirmation_kinds_are_accepted_whatever_they_name() {
    for kind in ["owner_confirm", "operator", ""] {
        let mut state = leased(LANE);
        release(&mut state, kind, "confirm-1", SHOWN + 9).expect(kind);
        assert!(revoking(&state), "{kind}");
    }
}
