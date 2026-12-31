//! T8's deliveries: each one that ends for good without a turn reaches the parent once, with its reason.

use akort_proto::v1::AgentState;

use super::*;
use crate::error::Rejection;
use crate::mission::interrupted_turn::tests::{
    CHILD, assert_failed_once, assert_goes_on, child_meta, child_state, claimed, completed_at,
    in_ledger, notices, put_family, restart_of, steer_of,
};
use crate::mission::{
    AgentOutboxPayload, OUTBOX_KIND_RESTART_AGENT, OUTBOX_KIND_SEND, OUTBOX_KIND_STEER, RestartEnd,
    fail_restart,
};

const REASON: &str = "the provider refused";

fn send() -> AgentOutboxPayload {
    AgentOutboxPayload::Send {
        agent_id: CHILD.to_owned(),
        thread_id: format!("thread-{CHILD}"),
        turn_id: "turn-2".to_owned(),
        turn_generation: 2,
        payload_text: "go".to_owned(),
        attachments: Vec::new(),
        command_id: "command".to_owned(),
        actor: String::new(),
        device_id: String::new(),
        target_bytes: Vec::new(),
        result_ref_bytes: Vec::new(),
        revision: 2,
    }
}

fn refuse_launch(tx: &mut Tx) -> Result<(), Rejection> {
    put_family(tx, "implementer", 1, true);
    child_meta(tx).last_turn_end = Some(completed_at(1));
    let row = claimed(tx, OUTBOX_KIND_SEND, &send(), None)?;
    assert!(fail_dispatched(tx, row, REASON.into(), None)?);
    Ok(())
}

fn fail_open_restart(tx: &mut Tx) -> Result<(), Rejection> {
    put_family(tx, "implementer", 1, false);
    let row = claimed(tx, OUTBOX_KIND_RESTART_AGENT, &restart_of(1), None)?;
    let end = fail_restart(tx, row, REASON.into(), false)?;
    assert_eq!(end, RestartEnd::Failed);
    Ok(())
}

/// `settle_turn` answers `StaleTurn` here, and the delivery hook must still run.
fn fail_restart_of_an_older_turn(tx: &mut Tx) -> Result<(), Rejection> {
    put_family(tx, "implementer", 2, true);
    let row = claimed(tx, OUTBOX_KIND_RESTART_AGENT, &restart_of(1), None)?;
    let end = fail_restart(tx, row, REASON.into(), false)?;
    assert_eq!(end, RestartEnd::Failed);
    Ok(())
}

#[test]
fn a_delivery_that_ends_for_good_reaches_the_parent_once_with_its_reason() {
    type Case = (&'static str, fn(&mut Tx) -> Result<(), Rejection>);
    let cases: [Case; 3] = [
        ("launch refused", refuse_launch),
        ("restart failed", fail_open_restart),
        (
            "restart of an older turn failed",
            fail_restart_of_an_older_turn,
        ),
    ];
    for (case, run) in cases {
        in_ledger(|tx| {
            run(tx)?;
            assert_failed_once(tx, REASON, case);
            Ok(())
        });
    }
}

#[test]
fn a_refused_steer_only_returns_its_draft() {
    in_ledger(|tx| {
        put_family(tx, "implementer", 1, true);
        let steer = steer_of(v1::SteerMethod::SendNow);
        let row = claimed(tx, OUTBOX_KIND_STEER, &steer, None)?;
        assert!(fail_dispatched(tx, row, REASON.into(), None)?);
        assert_goes_on(tx, "steer");
        Ok(())
    });
}

/// A stale Send says nothing about the work: the last turn decides again.
#[test]
fn a_stale_send_applies_the_completion_rule_again() {
    in_ledger(|tx| {
        put_family(tx, "implementer", 1, true);
        child_meta(tx).last_turn_end = Some(completed_at(1));
        let mut row = claimed(tx, OUTBOX_KIND_SEND, &send(), None)?;
        row.origin.pin_gen += 1;
        let settled = settle_dispatched(tx, row, None)?;
        assert_eq!(settled, Dispatched::Settled);
        assert_eq!(child_state(tx), Some(AgentState::Done));
        assert_eq!(notices(tx).len(), 1);
        Ok(())
    });
}

mod steers;
