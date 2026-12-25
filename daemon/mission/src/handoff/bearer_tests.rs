use crate::session::{Prepared, SessionBinding, SessionLaunch};
use crate::state::DaemonState;
use crate::storage::run_detached;
use crate::test_support::two_made_up_providers;

use super::*;

/// Whether switching from another harness to `to` restarts the agent, its session on `to` being warm or absent.
fn restarts(to: &str, warm: bool) -> bool {
    let route = |harness| Route {
        harness,
        model: "m",
        account: "acct",
    };
    let mut state = DaemonState::default();
    run_detached(&mut state, "env", chrono::Utc::now(), |tx| {
        tx.install_providers(two_made_up_providers());
        if warm {
            let launch = SessionLaunch {
                pid: None,
                start_identity: None,
                external_session_id: "native".into(),
                control_channel_uri: None,
                session_bind_token: SessionBinding::fresh(Prepared::default()).session_bind_token,
                process_group_token: None,
            };
            store::create_warm(tx, &route(to).session_key("a1"), &launch, 1).expect("warm");
        }
        let (from, to) = (route("elsewhere"), route(to));
        needs_restart(tx, "a1", from, to, ContextPolicy::Keep, false)
    })
    .expect("no storage error")
    .expect("accepted")
}

#[test]
fn a_warm_session_restarts_when_its_provider_seals_the_bearer() {
    assert!(restarts("quill-1", true));
    assert!(!restarts("sable-1", true));
}

#[test]
fn a_warm_session_of_an_unknown_harness_restarts_instead_of_being_trusted() {
    for unknown in ["acp", "quill_1", "nobody"] {
        assert!(restarts(unknown, true), "{unknown}");
    }
}

#[test]
fn without_a_warm_session_there_is_nothing_to_restart() {
    for harness in ["quill-1", "sable-1", "nobody"] {
        assert!(!restarts(harness, false), "{harness}");
    }
}
