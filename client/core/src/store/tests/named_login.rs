//! A named sign-in is read from its receipt, whichever of its phases arrives first.

use super::helpers::{reference, test_state};
use crate::store::{NamedLoginOutcome, State, named_login_outcome};
use crate::v1::{self, IssueCode, ReceiptPhase, event::Change};

const REQUEST: &str = "req-login";

fn receipt(phase: ReceiptPhase, result: Option<v1::Ref>, issue: Option<v1::Issue>) -> v1::Receipt {
    v1::Receipt {
        client_request_id: REQUEST.into(),
        phase: Some(phase as i32),
        result,
        issue,
        ..Default::default()
    }
}

fn accepted() -> v1::Receipt {
    let session = reference("local_account_login", "local-login-1", 1);
    receipt(ReceiptPhase::Accepted, session, None)
}

fn refused(phase: ReceiptPhase, code: IssueCode, blockers: Option<v1::Ref>) -> v1::Receipt {
    let issue = v1::Issue {
        code: Some(code as i32),
        blockers,
        ..Default::default()
    };
    receipt(phase, None, Some(issue))
}

fn deliver(state: &mut State, receipt: v1::Receipt) -> NamedLoginOutcome {
    state.apply_event(v1::Event {
        event_id: String::new(),
        client_request_id: Some(REQUEST.into()),
        change: Some(Change::Receipt(receipt)),
    });
    named_login_outcome(&state.view, REQUEST)
}

#[test]
fn an_unanswered_or_only_accepted_sign_in_is_open() {
    let mut state = test_state();
    assert_eq!(
        named_login_outcome(&state.view, REQUEST),
        NamedLoginOutcome::Open
    );
    assert_eq!(deliver(&mut state, accepted()), NamedLoginOutcome::Open);
    assert_eq!(
        named_login_outcome(&state.view, "req-other"),
        NamedLoginOutcome::Open
    );
}

#[test]
fn a_later_phase_replaces_accepted_and_is_never_taken_back() {
    let source = || reference("account_sources", "claude-work", 1);
    let blocked = || refused(ReceiptPhase::Rejected, IssueCode::GateBlocked, source());
    let account_id = || "claude-work".to_owned();
    let cases = [
        (
            receipt(ReceiptPhase::Completed, source(), None),
            NamedLoginOutcome::Added {
                account_id: account_id(),
            },
        ),
        (
            blocked(),
            NamedLoginOutcome::AlreadyConnected {
                account_id: account_id(),
            },
        ),
        (
            refused(ReceiptPhase::Failed, IssueCode::ProviderFailure, None),
            NamedLoginOutcome::Failed,
        ),
        (
            refused(ReceiptPhase::Rejected, IssueCode::RevisionConflict, None),
            NamedLoginOutcome::Refused,
        ),
        (
            refused(ReceiptPhase::Rejected, IssueCode::GateBlocked, None),
            NamedLoginOutcome::Refused,
        ),
        (
            receipt(
                ReceiptPhase::Completed,
                reference("local_account_login", "local-login-1", 1),
                None,
            ),
            NamedLoginOutcome::Failed,
        ),
    ];
    for (settled, expected) in cases {
        let mut state = test_state();
        deliver(&mut state, accepted());
        assert_eq!(deliver(&mut state, settled.clone()), expected);
        assert_eq!(deliver(&mut state, accepted()), expected);

        let mut early = test_state();
        assert_eq!(deliver(&mut early, settled), expected);
        assert_eq!(deliver(&mut early, accepted()), expected);
    }
}
