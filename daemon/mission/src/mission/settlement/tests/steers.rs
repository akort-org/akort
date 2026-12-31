//! A Steer whose row outlived the turn it was meant for: its end lets the child end.

use super::*;
use crate::mission::completion;

/// The turn completes while the Steer's row is still claimed, so the row alone keeps the child going.
fn completed_under_steer(tx: &mut Tx, case: &str) -> Result<ClaimSettlement, Rejection> {
    put_family(tx, "implementer", 1, true);
    let steer = steer_of(v1::SteerMethod::SendNow);
    let row = claimed(tx, OUTBOX_KIND_STEER, &steer, None)?;
    completion::on_attempt_settled(tx, CHILD, completed_at(1))?;
    assert_goes_on(tx, case);
    Ok(row)
}

fn assert_done_once(tx: &Tx, case: &str) {
    assert_eq!(child_state(tx), Some(AgentState::Done), "{case}");
    assert_eq!(notices(tx).len(), 1, "{case}");
}

#[test]
fn a_steer_accepted_after_its_turn_completed_lets_the_child_end() {
    in_ledger(|tx| {
        let row = completed_under_steer(tx, "accepted")?;
        assert_eq!(settle_dispatched(tx, row, None)?, Dispatched::Settled);
        assert_done_once(tx, "accepted");
        Ok(())
    });
}

#[test]
fn a_steer_refused_after_its_turn_completed_lets_the_child_end() {
    in_ledger(|tx| {
        let row = completed_under_steer(tx, "refused")?;
        assert!(fail_dispatched(tx, row, REASON.into(), None)?);
        assert_done_once(tx, "refused");
        Ok(())
    });
}
