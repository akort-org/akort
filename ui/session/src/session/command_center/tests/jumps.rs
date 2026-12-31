//! An agent jump that waits for its thread's tree ends exactly once, whatever the connection does meanwhile.

use std::sync::Arc;

use akort_client::shadow::atlas::{MISSION_LIVE, MISSION_SEARCH};
use akort_client::{ConnectionState, InterestPhase, InterestStatus, StoreSnapshot};
use gpui::{Entity, TestAppContext};

use super::super::AGENT_JUMP_DEADLINE;
use super::{make_agent, total_failures};
use crate::command_center::Jump;
use crate::session::{DesktopSession, PanelTab};
use crate::test_support::test_session;

pub(super) const WANTED: &str = "agent-wanted";

pub(super) fn jump_to(mission_id: &str) -> Jump {
    Jump::Agent {
        mission_id: mission_id.to_owned(),
        agent_id: WANTED.to_owned(),
    }
}

pub(super) fn set_tree(next: &mut StoreSnapshot, generation: u64, phase: InterestPhase) {
    let interests = Arc::make_mut(&mut next.interests);
    interests.retain(|i| i.interest_id != "tree");
    let applied_cursor = (phase == InterestPhase::Live).then_some(1);
    interests.push(InterestStatus {
        interest_id: "tree".to_owned(),
        generation,
        phase,
        applied_cursor,
        caught_up: applied_cursor.is_some(),
    });
}

/// Adds the root of the destination and, if `has_wanted`, the agent of the jump below it.
pub(super) fn add_agents(next: &mut StoreSnapshot, has_wanted: bool) {
    let root_id = next.missions[MISSION_SEARCH].root_id.clone();
    let agents = Arc::make_mut(&mut next.agents);
    let root = make_agent(&root_id, "thread-search-root");
    agents.insert(root_id.clone(), root);
    if has_wanted {
        let mut wanted = make_agent(WANTED, "thread-wanted");
        wanted.parent_id = Some(root_id);
        agents.insert(WANTED.to_owned(), wanted);
    }
}

/// A session whose jump into another thread waits for that thread's tree, and the tree's generation.
pub(super) fn waiting(cx: &mut TestAppContext) -> (Entity<DesktopSession>, u64) {
    let session = test_session(cx, false);
    let tree_gen = session.update(cx, |s, cx| {
        s.detach_store_feed();
        s.set_tab(PanelTab::Plan, cx);
        s.jump(jump_to(MISSION_SEARCH), cx);
        assert_eq!(s.active_mission_id, MISSION_SEARCH);
        assert_waits(s);
        s.store.snapshot().interest("tree").unwrap().generation
    });
    (session, tree_gen)
}

pub(super) fn publish(
    cx: &mut TestAppContext,
    session: &Entity<DesktopSession>,
    edit: impl FnOnce(&mut StoreSnapshot),
) {
    session.update(cx, |s, cx| s.publish_edit_for_test(edit, cx));
}

fn assert_waits(s: &DesktopSession) {
    assert!(s.center.pending_agent_jump.is_some());
    assert_eq!(s.inline_agent, None);
    assert_eq!(total_failures(s), 0);
}

fn assert_failed_once(s: &DesktopSession, reason: &str) {
    assert_eq!(s.center.pending_agent_jump, None);
    assert_eq!(s.inline_agent, None);
    assert_eq!(total_failures(s), 1);
    let shown = s.last_error.as_deref().unwrap();
    assert!(shown.contains(reason), "{shown}");
}

/// Lets the deadline of every jump so far pass.
pub(super) fn pass_deadline(cx: &mut TestAppContext) {
    cx.background_executor.advance_clock(AGENT_JUMP_DEADLINE);
    cx.run_until_parked();
}

#[gpui::test]
fn a_jump_survives_a_reconnect_without_a_tree_frame(cx: &mut TestAppContext) {
    let (session, tree_gen) = waiting(cx);
    publish(cx, &session, |next| {
        set_tree(next, tree_gen, InterestPhase::Loading);
    });
    publish(cx, &session, |next| {
        next.connection = ConnectionState::Reconnecting { attempt: 1 };
    });
    publish(cx, &session, |next| {
        next.connection = ConnectionState::Live;
        set_tree(next, tree_gen + 1, InterestPhase::Subscribing);
    });
    session.read_with(cx, |s, _| assert_waits(s));

    publish(cx, &session, |next| {
        set_tree(next, tree_gen + 1, InterestPhase::Live);
        add_agents(next, true);
    });
    let opened = |s: &DesktopSession| s.inline_agent.as_ref().map(|a| a.agent_id.clone());
    session.read_with(cx, |s, _| {
        assert_eq!(opened(s).as_deref(), Some(WANTED));
        assert_eq!(s.center.pending_agent_jump, None);
    });
    pass_deadline(cx);
    session.read_with(cx, |s, _| {
        assert_eq!(opened(s).as_deref(), Some(WANTED));
        assert_eq!(total_failures(s), 0);
    });
}

#[gpui::test]
fn only_the_tree_of_the_destination_decides_a_jump(cx: &mut TestAppContext) {
    let (session, tree_gen) = waiting(cx);
    publish(cx, &session, |next| {
        set_tree(next, tree_gen - 1, InterestPhase::Live);
        add_agents(next, false);
    });
    session.read_with(cx, |s, _| assert_waits(s));

    publish(cx, &session, |next| {
        set_tree(next, tree_gen, InterestPhase::Live);
    });
    session.read_with(cx, |s, _| assert_failed_once(s, "no longer available"));
    pass_deadline(cx);
    session.read_with(cx, |s, _| assert_eq!(total_failures(s), 1));
}

#[gpui::test]
fn a_tree_that_the_host_refuses_fails_the_jump(cx: &mut TestAppContext) {
    let (session, tree_gen) = waiting(cx);
    publish(cx, &session, |next| {
        set_tree(next, tree_gen, InterestPhase::Failed("not served".into()));
    });
    session.read_with(cx, |s, _| assert_failed_once(s, "not served"));
}

#[gpui::test]
fn a_lost_connection_is_reported_at_the_deadline(cx: &mut TestAppContext) {
    let (session, _) = waiting(cx);
    publish(cx, &session, |next| {
        next.connection = ConnectionState::Reconnecting { attempt: 9 };
    });
    session.read_with(cx, |s, _| assert_waits(s));
    pass_deadline(cx);
    session.read_with(cx, |s, _| assert_failed_once(s, "connection is lost"));
}

#[gpui::test]
fn a_closed_connection_is_reported_at_once(cx: &mut TestAppContext) {
    let (session, _) = waiting(cx);
    publish(cx, &session, |next| {
        next.connection = ConnectionState::Closed;
    });
    session.read_with(cx, |s, _| assert_failed_once(s, "connection is closed"));
}

#[gpui::test]
fn a_newer_navigation_cancels_a_jump_without_a_word(cx: &mut TestAppContext) {
    let (session, tree_gen) = waiting(cx);
    session.update(cx, |s, cx| s.set_tab(PanelTab::Plan, cx));
    publish(cx, &session, |next| {
        set_tree(next, tree_gen, InterestPhase::Live);
        add_agents(next, true);
    });
    pass_deadline(cx);
    session.read_with(cx, |s, _| {
        assert_eq!(s.center.pending_agent_jump, None);
        assert_eq!(s.inline_agent, None);
        assert_eq!(s.active_tab, PanelTab::Plan);
        assert_eq!(total_failures(s), 0);
    });
}

#[gpui::test]
fn opening_the_import_dialog_cancels_a_jump(cx: &mut TestAppContext) {
    let (session, tree_gen) = waiting(cx);
    session.update(cx, |s, cx| s.open_import_modal(cx));
    publish(cx, &session, |next| {
        set_tree(next, tree_gen, InterestPhase::Live);
        add_agents(next, true);
    });
    pass_deadline(cx);
    session.read_with(cx, |s, _| {
        assert!(s.import_modal_open);
        assert_eq!(s.inline_agent, None);
        assert_eq!(total_failures(s), 0);
    });
}

#[gpui::test]
fn the_deadline_of_an_older_jump_does_not_end_a_newer_one(cx: &mut TestAppContext) {
    let (session, _) = waiting(cx);
    cx.background_executor
        .advance_clock(AGENT_JUMP_DEADLINE / 2);
    session.update(cx, |s, cx| s.jump(jump_to(MISSION_SEARCH), cx));
    cx.background_executor
        .advance_clock(AGENT_JUMP_DEADLINE / 2);
    cx.run_until_parked();
    session.read_with(cx, |s, _| assert_waits(s));
    pass_deadline(cx);
    session.read_with(cx, |s, _| assert_failed_once(s, "too long"));
}

#[gpui::test]
fn an_agent_that_is_already_known_opens_at_once(cx: &mut TestAppContext) {
    let session = test_session(cx, false);
    session.update(cx, |s, cx| {
        s.detach_store_feed();
        s.publish_edit_for_test(|next| add_agents(next, true), cx);
        assert_eq!(s.active_mission_id, MISSION_LIVE);
        s.jump(jump_to(MISSION_SEARCH), cx);
        assert_eq!(s.active_mission_id, MISSION_SEARCH);
        assert_eq!(s.inline_agent.as_ref().unwrap().agent_id, WANTED);
        assert_eq!(s.center.pending_agent_jump, None);
    });
}
