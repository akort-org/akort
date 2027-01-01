//! T26 (A1) and the second half of A2: an accepted turn is cut off, so nothing is left to deliver but one wake.

use super::rig::*;
use super::*;

#[test]
fn a_turn_cut_off_midway_continues_on_the_second_account_with_one_wake() {
    for signal in [login(), quota()] {
        pinned(|tx| {
            second_account(tx);
            let (key, delivery) = deliver(tx);
            cut_off(tx, &delivery, &signal);
            assert_eq!(pinned_account(tx, AGENT).as_deref(), Some(SECOND));
            assert_eq!(hold(tx), None);
            let meta = &tx.internal_ref().agents[AGENT];
            assert!(meta.turn_settled && meta.active_attempt.is_none());
            assert_eq!(inbox(tx, AGENT), [format!("rollover-resumed:{key}")]);
            let open = open_sends(tx, AGENT);
            assert_eq!(open.len(), 1, "{open:?}");
            free(tx, SECOND);
            free(tx, ACCOUNT);
            assert_eq!(open_sends(tx, AGENT), open, "no second turn");
            claim(tx, &open[0]);
        });
    }
}

#[test]
fn an_older_login_continues_the_turn_on_the_same_account() {
    pinned(|tx| {
        second_account(tx);
        let (key, delivery) = deliver(tx);
        tx.sql
            .execute("UPDATE account_sources SET credential_epoch = 2", [])
            .expect("signed in again");
        cut_off(tx, &delivery, &login());
        assert!(!marked(tx));
        assert_eq!(hold(tx), None);
        assert_eq!(pinned_account(tx, AGENT).as_deref(), Some(ACCOUNT));
        assert_eq!(inbox(tx, AGENT), [format!("rollover-resumed:{key}")]);
        assert_eq!(open_sends(tx, AGENT).len(), 1);
    });
}

#[test]
fn a_held_agent_with_nothing_pending_gets_one_wake_when_its_hold_ends() {
    type End = fn(&mut Tx);
    let ways: [(End, &str, &str); 2] = [
        (sign_in, "credential-restored:acct-1:1", ACCOUNT),
        (|tx| free(tx, SECOND), "credential-moved:1", SECOND),
    ];
    for (end, wake, account) in ways {
        pinned(|tx| {
            let (_, delivery) = deliver(tx);
            cut_off(tx, &delivery, &login());
            assert_eq!(hold(tx), Some(credential()));
            assert_eq!(state(tx), Some(AgentState::NeedsYou));
            assert_eq!(open_sends(tx, AGENT), Vec::<String>::new());
            second_account(tx);
            for _ in 0..2 {
                end(tx);
                assert_eq!(hold(tx), None);
                assert_eq!(pinned_account(tx, AGENT).as_deref(), Some(account));
                assert_eq!(inbox(tx, AGENT), [wake]);
                assert_eq!(open_sends(tx, AGENT).len(), 1);
            }
        });
    }
}

#[test]
fn a_quota_hold_without_another_account_waits_for_its_reset() {
    pinned(|tx| {
        let (_, delivery) = deliver(tx);
        cut_off(tx, &delivery, &quota());
        let held = hold(tx);
        assert!(
            matches!(
                held,
                Some(HoldReason::Outage {
                    resets_at: Some(3_600_000),
                    ..
                })
            ),
            "{held:?}"
        );
        assert_eq!(open_sends(tx, AGENT), Vec::<String>::new());
    });
}
