//! What the claim gate answers and writes for every state a folder can be in.

use std::path::PathBuf;

use akort_daemon_kernel::test_support::TempDir;

use super::*;
use crate::mission::interrupted_turn::tests::{CHILD, LEAD, in_ledger, put_family};

fn gate(tx: &mut Tx, agent_id: &str) -> ClaimGate {
    claim_gate(tx, agent_id).expect("gate")
}

fn missing(dir: &TempDir) -> PathBuf {
    dir.0.join("gone")
}

fn session(tx: &Tx, agent_id: &str, harness: &str, state: &str, session_gen: i64) -> SessionKey {
    tx.sql
        .execute(
            "INSERT INTO session_handles (agent_id, harness_key, provider_key, account_key, state, session_gen)
             VALUES (?1, ?2, 'provider', 'account', ?3, ?4)",
            params![agent_id, harness, state, session_gen],
        )
        .expect("session row");
    SessionKey {
        agent_id: agent_id.to_owned(),
        harness_key: harness.to_owned(),
        provider_key: "provider".to_owned(),
        account_key: "account".to_owned(),
    }
}

#[test]
fn every_state_answers_the_owner_and_a_sharer_alike_and_changes_nothing() {
    let dir = TempDir::new("gate-states");
    let failed = ClaimGate::Failed {
        reason: ERROR.to_owned(),
    };
    for (state, expected) in [
        (CheckoutState::Provisioning, ClaimGate::Blocked),
        (CheckoutState::Ready, ClaimGate::Ready),
        (CheckoutState::Removing, ClaimGate::Blocked),
        (CheckoutState::Removed, ClaimGate::Blocked),
        (CheckoutState::Failed, failed),
    ] {
        in_ledger(|tx| {
            put_family(tx, "implementer", 1, true);
            own(tx, LEAD, worktree(state, &dir.0));
            share(tx, CHILD, LEAD);
            let before = stored(tx, LEAD);
            for agent_id in [LEAD, CHILD] {
                assert_eq!(gate(tx, agent_id), expected, "{state:?} {agent_id}");
            }
            assert_eq!(stored(tx, LEAD), before, "{state:?}");
            Ok(())
        });
    }
}

#[test]
fn an_agent_in_the_missions_folder_is_always_ready() {
    in_ledger(|tx| {
        put_family(tx, "implementer", 1, true);
        assert_eq!(gate(tx, CHILD), ClaimGate::Ready);
        assert!(!uses_checkout(tx.state(), CHILD));
        assert_eq!(folder_owner(tx.state(), CHILD), None);
        Ok(())
    });
}

/// I4: a sharer without a folder never falls back to the project's.
#[test]
fn a_sharer_whose_owner_is_unknown_or_has_no_worktree_fails_and_names_it() {
    for owner in ["ghost", LEAD] {
        in_ledger(|tx| {
            put_family(tx, "implementer", 1, true);
            share(tx, CHILD, owner);
            let answer = gate(tx, CHILD);
            assert!(
                matches!(&answer, ClaimGate::Failed { reason } if reason.contains(owner)),
                "{owner}: {answer:?}"
            );
            Ok(())
        });
    }
}

#[test]
fn a_stopped_or_paused_agent_changes_nothing() {
    let dir = TempDir::new("gate-fenced");
    let gone = missing(&dir);
    let stop = |tx: &mut Tx| meta_of(tx, CHILD).explicit_stop = true;
    let pause = |tx: &mut Tx| {
        let mut mission = tx.get::<v1::Mission>("mission").cloned().expect("mission");
        mission.pause_phase = Some(v1::PausePhase::Paused as i32);
        tx.put(mission);
    };
    let fences: [fn(&mut Tx); 2] = [stop, pause];
    for fence in fences {
        in_ledger(|tx| {
            put_family(tx, "implementer", 1, true);
            own(tx, CHILD, worktree(CheckoutState::Ready, &gone));
            fence(tx);
            assert_eq!(gate(tx, CHILD), ClaimGate::Ready);
            assert_eq!(
                stored(tx, CHILD),
                worktree(CheckoutState::Ready, &gone),
                "the deleted folder is not looked at"
            );
            meta_of(tx, CHILD).checkout = None;
            share(tx, CHILD, "ghost");
            assert_eq!(gate(tx, CHILD), ClaimGate::Ready, "nor is its owner");
            Ok(())
        });
    }
}

#[test]
fn a_deleted_folder_is_provisioned_again_and_lists_every_open_session() {
    let dir = TempDir::new("gate-gone");
    let gone = missing(&dir);
    in_ledger(|tx| {
        put_family(tx, "implementer", 1, true);
        own(tx, LEAD, worktree(CheckoutState::Ready, &gone));
        share(tx, CHILD, LEAD);
        let owners = session(tx, LEAD, "codex", "warm", 3);
        let sharers = session(tx, CHILD, "claude", "hibernated", 7);
        let closed = session(tx, CHILD, "codex", "closed", 2);
        // Its own open attempt does not keep the asking agent waiting.
        meta_of(tx, CHILD).active_attempt = Some(attempt("send:0", 1));

        assert_eq!(gate(tx, CHILD), ClaimGate::Blocked);
        let now = stored(tx, LEAD);
        let mut stale = now.stale_sessions.clone();
        stale.sort();
        let mut expected = vec![
            (session_process_id(&owners), 3),
            (session_process_id(&sharers), 7),
        ];
        expected.sort();
        assert_eq!(stale, expected);
        assert_eq!(
            now,
            AgentCheckout {
                state: CheckoutState::Provisioning,
                generation: 5,
                stale_sessions: now.stale_sessions.clone(),
                ..worktree(CheckoutState::Ready, &gone)
            },
            "branch, base and was_ready stay"
        );
        let state = tx.state();
        assert!(session_is_stale(state, &owners, 3) && session_is_stale(state, &sharers, 7));
        assert!(!session_is_stale(state, &sharers, 8), "launched again");
        assert!(!session_is_stale(state, &sharers, 6), "another generation");
        assert!(!session_is_stale(state, &closed, 2), "never listed");

        assert_eq!(gate(tx, LEAD), ClaimGate::Blocked);
        assert_eq!(stored(tx, LEAD), now, "a second Send changes nothing");
        Ok(())
    });
}

#[test]
fn another_users_open_turn_keeps_a_deleted_folder_as_it_is() {
    let dir = TempDir::new("gate-busy");
    let gone = missing(&dir);
    in_ledger(|tx| {
        put_family(tx, "implementer", 1, true);
        own(tx, LEAD, worktree(CheckoutState::Ready, &gone));
        share(tx, CHILD, LEAD);
        meta_of(tx, LEAD).active_attempt = Some(attempt("send:0", 1));
        assert_eq!(gate(tx, CHILD), ClaimGate::Blocked);
        assert_eq!(stored(tx, LEAD), worktree(CheckoutState::Ready, &gone));

        meta_of(tx, LEAD).active_attempt = None;
        assert_eq!(gate(tx, CHILD), ClaimGate::Blocked);
        assert_eq!(stored(tx, LEAD).state, CheckoutState::Provisioning);
        Ok(())
    });
}

/// A pending restart has opened its turn already, but nothing runs in it.
#[test]
fn two_pending_restarts_do_not_wait_for_each_other() {
    let dir = TempDir::new("gate-restarts");
    in_ledger(|tx| {
        put_family(tx, "implementer", 1, false);
        meta_of(tx, LEAD).turn_settled = false;
        own(tx, LEAD, worktree(CheckoutState::Ready, &missing(&dir)));
        share(tx, CHILD, LEAD);
        assert_eq!(gate(tx, CHILD), ClaimGate::Blocked);
        assert_eq!(stored(tx, LEAD).state, CheckoutState::Provisioning);
        Ok(())
    });
}

#[test]
fn an_adopted_worktree_is_not_looked_at() {
    let dir = TempDir::new("gate-adopted");
    in_ledger(|tx| {
        put_family(tx, "implementer", 1, true);
        let adopted = AgentCheckout {
            adopted: true,
            ..worktree(CheckoutState::Ready, &missing(&dir))
        };
        own(tx, CHILD, adopted.clone());
        assert_eq!(gate(tx, CHILD), ClaimGate::Ready);
        assert_eq!(stored(tx, CHILD), adopted);
        Ok(())
    });
}

/// A file where a parent folder should be is neither "there" nor "not found".
#[cfg(unix)]
#[test]
fn a_folder_that_cannot_be_looked_at_blocks_and_stays_ready() {
    let dir = TempDir::new("gate-unreadable");
    let file = dir.0.join("file");
    std::fs::write(&file, "x").expect("write");
    let path = file.join("below");
    in_ledger(|tx| {
        put_family(tx, "implementer", 1, true);
        own(tx, CHILD, worktree(CheckoutState::Ready, &path));
        assert_eq!(gate(tx, CHILD), ClaimGate::Blocked);
        assert_eq!(stored(tx, CHILD), worktree(CheckoutState::Ready, &path));
        Ok(())
    });
}

#[test]
fn stale_entries_go_once_their_session_is_gone_closed_or_launched_again() {
    let dir = TempDir::new("gate-prune");
    in_ledger(|tx| {
        put_family(tx, "implementer", 1, true);
        let stays = session(tx, CHILD, "stays", "warm", 3);
        let moved = session(tx, CHILD, "moved", "warm", 4);
        let closed = session(tx, CHILD, "closed", "closed", 3);
        let unknown = SessionKey {
            harness_key: "unknown".to_owned(),
            ..stays.clone()
        };
        let listed = [&stays, &moved, &closed, &unknown];
        let checkout = AgentCheckout {
            stale_sessions: listed.map(|key| (session_process_id(key), 3)).to_vec(),
            ..worktree(CheckoutState::Ready, &dir.0)
        };
        own(tx, CHILD, checkout);
        assert_eq!(gate(tx, CHILD), ClaimGate::Ready);
        let kept = stored(tx, CHILD).stale_sessions;
        assert_eq!(kept, [(session_process_id(&stays), 3)]);
        Ok(())
    });
}
