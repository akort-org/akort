//! F26: a held agent whose Stop released its pin, and holds that end while their agent is behind a fence.

use super::rig::*;
use super::*;
use crate::scheduler::release_pin;

/// Held, then stopped: the pin is gone, only the route events remember it.
fn stopped_while_held(tx: &mut Tx) {
    hold_for_login(tx, AGENT);
    stop(tx);
    let kind = v1::RouteEventKind::Stopped;
    release_pin(tx, AGENT, kind, "explicit_stop").expect("released");
}

#[test]
fn a_resume_takes_the_released_route_to_another_account() {
    pinned(|tx| {
        stopped_while_held(tx);
        second_account(tx);
        resume(tx).expect("resumed");
        let pin = tx.get::<v1::Pin>(AGENT).cloned().expect("pin");
        assert_eq!(
            (pin.account_key.as_str(), pin.route),
            (SECOND, Some(route()))
        );
        assert_eq!(hold(tx), None);
        let meta = &tx.internal_ref().agents[AGENT];
        assert!(!meta.explicit_stop && !meta.awaiting_repin);
        assert_eq!(inbox(tx, AGENT), ["credential-moved:1"]);
        assert_eq!(open_sends(tx, AGENT).len(), 1);
    });
}

#[test]
fn a_resume_never_goes_back_to_the_rejected_account() {
    pinned(|tx| {
        stopped_while_held(tx);
        names_the_account(resume(tx).err());
        assert_eq!(tx.get::<v1::Pin>(AGENT), None);
        assert_eq!(hold(tx), Some(credential()));
    });
}

#[test]
fn an_agent_that_never_ran_leaves_from_its_policys_route() {
    held(AgentState::NeedsYou, None, |tx| {
        agent(tx, AGENT, THREAD);
        account(tx, ACCOUNT, 0, "codex", "pool");
        second_account(tx);
        hold_for_login(tx, AGENT);
        let stays = retry_held(tx, AGENT).expect("retry").stays();
        assert!(stays, "it has no route at all");
        tx.put(v1::FallbackPolicy {
            r#ref: Some(tx.make_ref("policies", "p1", 1)),
            primary: Some(route()),
            ..Default::default()
        });
        let meta = tx.internal().agents.get_mut(AGENT).expect("meta");
        meta.policy_id = Some("p1".into());
        assert_eq!(retry_held(tx, AGENT).expect("retry"), HeldRetry::Moved);
        assert_eq!(pinned_account(tx, AGENT).as_deref(), Some(SECOND));
    });
}

#[test]
fn a_sign_in_only_frees_a_stopped_agent() {
    pinned(|tx| {
        stopped_while_held(tx);
        sign_in(tx);
        assert_eq!(hold(tx), None);
        assert_eq!(state(tx), Some(AgentState::Stopped));
        assert_eq!(inbox(tx, AGENT), Vec::<String>::new());
        assert_eq!(open_sends(tx, AGENT), Vec::<String>::new());
    });
}

#[test]
fn a_sign_in_during_a_pause_takes_effect_on_resume() {
    pinned(|tx| {
        let key = send(tx, AGENT, THREAD);
        hold_for_login(tx, AGENT);
        set_pause(tx, v1::PausePhase::Paused);
        sign_in(tx);
        assert!(!marked(tx));
        assert_eq!(hold(tx), Some(credential()));
        assert_eq!(state(tx), Some(AgentState::NeedsYou));
        set_pause(tx, v1::PausePhase::Live);
        assert_eq!(retry_held(tx, AGENT).expect("retry"), HeldRetry::Moved);
        assert_eq!(hold(tx), None);
        assert_eq!(pinned_account(tx, AGENT).as_deref(), Some(ACCOUNT));
        assert_eq!(inbox(tx, AGENT), ["credential-restored:acct-1:1"]);
        assert_eq!(open_sends(tx, AGENT), std::slice::from_ref(&key));
        claim(tx, &key);
    });
}
