//! A row loses its link once a jump has found the target to be gone for certain.

use std::sync::Arc;

use akort_client::shadow::atlas::MISSION_SEARCH;
use akort_client::{ConnectionState, InterestPhase, StoreSnapshot};
use gpui::TestAppContext;

use super::jumps::{WANTED, add_agents, jump_to, pass_deadline, publish, set_tree, waiting};
use super::total_failures;
use crate::command_center::{Jump, PulseCache, RecentQuery, pulse, pulse_cached, recent};
use crate::session::DesktopSession;
use crate::test_support::test_session;
use crate::v1;

fn row(cursor: u64, kind: v1::ActivityKind) -> v1::ActivityEvent {
    v1::ActivityEvent {
        r#ref: Some(v1::Ref {
            kind: "activity".to_owned(),
            id: format!("{cursor:020}-{cursor:032x}"),
            ..Default::default()
        }),
        kind: Some(kind as i32),
        severity: Some(v1::ActivitySeverity::Error as i32),
        count: 1,
        ..Default::default()
    }
}

fn schedule_row(cursor: u64, task: &str) -> v1::ActivityEvent {
    v1::ActivityEvent {
        subject: Some(v1::Ref {
            kind: "schedule_run".to_owned(),
            id: format!("{task}#1"),
            ..Default::default()
        }),
        ..row(cursor, v1::ActivityKind::ScheduledRunFailed)
    }
}

fn agent_row(cursor: u64) -> v1::ActivityEvent {
    v1::ActivityEvent {
        mission_id: Some(MISSION_SEARCH.to_owned()),
        agent_id: Some(WANTED.to_owned()),
        ..row(cursor, v1::ActivityKind::AgentFailed)
    }
}

fn load_journal(next: &mut StoreSnapshot, rows: impl IntoIterator<Item = v1::ActivityEvent>) {
    let feed = Arc::make_mut(&mut next.activity);
    let keyed = rows.into_iter().map(|row| {
        let id = row.r#ref.as_ref().unwrap().id.clone();
        (id, row)
    });
    feed.rows = keyed.collect();
    feed.loads += 1;
    set_caught_up(next, true);
}

fn set_caught_up(next: &mut StoreSnapshot, caught_up: bool) {
    let interests = Arc::make_mut(&mut next.interests);
    let environment = interests
        .iter_mut()
        .find(|i| i.interest_id == "environment");
    environment.unwrap().caught_up = caught_up;
}

fn add_schedule(next: &mut StoreSnapshot, task: &str) {
    let arrived = v1::ScheduledTask {
        id: task.to_owned(),
        ..Default::default()
    };
    Arc::make_mut(&mut next.scheduled_tasks).insert(task.to_owned(), arrived);
}

fn schedule(task: &str) -> Jump {
    Jump::Schedule(task.to_owned())
}

/// The links of the journal rows, newest first; the log's rows have none.
fn links(s: &DesktopSession) -> Vec<Jump> {
    let items = recent::items(s, &RecentQuery::default());
    items.into_iter().filter_map(|item| item.jump).collect()
}

#[gpui::test]
fn a_row_loses_its_link_until_the_journal_loads_again(cx: &mut TestAppContext) {
    let session = test_session(cx, false);
    session.update(cx, |s, cx| {
        s.detach_store_feed();
        let rows = || [schedule_row(1, "a"), schedule_row(2, "b")];
        s.publish_edit_for_test(|next| load_journal(next, rows()), cx);
        assert_eq!(links(s), [schedule("b"), schedule("a")]);
        let mut cache = PulseCache::default();
        pulse_cached(s, &mut cache);
        let gone = Arc::clone(&s.center.gone_targets);

        s.jump(schedule("a"), cx);
        assert_eq!(total_failures(s), 1);
        assert_eq!(links(s), [schedule("b")]);
        assert!(!Arc::ptr_eq(&gone, &s.center.gone_targets));
        assert_eq!(pulse_cached(s, &mut cache), &pulse(s));

        s.publish_edit_for_test(|next| load_journal(next, rows()), cx);
        assert_eq!(links(s), [schedule("b"), schedule("a")]);
        s.jump(schedule("b"), cx);
        assert_eq!(links(s), [schedule("a")]);
    });
}

#[gpui::test]
fn a_link_comes_back_when_its_target_arrives_after_all(cx: &mut TestAppContext) {
    let session = test_session(cx, false);
    session.update(cx, |s, cx| {
        s.detach_store_feed();
        let rows = [schedule_row(1, "a"), schedule_row(2, "b")];
        s.publish_edit_for_test(|next| load_journal(next, rows), cx);
        s.jump(schedule("a"), cx);
        s.jump(schedule("b"), cx);
        assert_eq!(links(s), []);

        let gone = Arc::clone(&s.center.gone_targets);
        s.publish_edit_for_test(|_| {}, cx);
        assert!(
            Arc::ptr_eq(&gone, &s.center.gone_targets),
            "nothing changed"
        );
        s.publish_edit_for_test(|next| add_schedule(next, "a"), cx);
        assert!(!Arc::ptr_eq(&gone, &s.center.gone_targets));
        assert_eq!(links(s), [schedule("a")]);
    });
}

#[gpui::test]
fn a_click_before_the_missed_events_arrive_proves_nothing(cx: &mut TestAppContext) {
    let session = test_session(cx, false);
    session.update(cx, |s, cx| {
        s.detach_store_feed();
        let ready = |next: &mut StoreSnapshot| {
            load_journal(next, [schedule_row(1, "a")]);
            set_caught_up(next, false);
        };
        s.publish_edit_for_test(ready, cx);
        s.jump(schedule("a"), cx);
        assert_eq!(total_failures(s), 1);
        assert_eq!(links(s), [schedule("a")]);

        let replayed = |next: &mut StoreSnapshot| {
            add_schedule(next, "a");
            set_caught_up(next, true);
        };
        s.publish_edit_for_test(replayed, cx);
        assert_eq!(links(s), [schedule("a")]);
        s.jump(schedule("a"), cx);
        assert_eq!(s.selected_schedule_id.as_deref(), Some("a"));
    });
}

#[gpui::test]
fn only_targets_that_a_row_names_are_remembered(cx: &mut TestAppContext) {
    let session = test_session(cx, false);
    session.update(cx, |s, cx| {
        s.detach_store_feed();
        let rows = [schedule_row(1, "a"), schedule_row(2, "b")];
        s.publish_edit_for_test(|next| load_journal(next, rows), cx);
        s.jump(schedule("unnamed"), cx);
        assert!(s.center.gone_targets.is_empty());

        s.jump(schedule("a"), cx);
        let evict = |next: &mut StoreSnapshot| {
            Arc::make_mut(&mut next.activity).rows.pop_first();
        };
        s.publish_edit_for_test(evict, cx);
        s.jump(schedule("b"), cx);
        assert_eq!(*s.center.gone_targets, [schedule("b")].into());
    });
}

#[gpui::test]
fn a_row_keeps_its_link_while_the_lists_are_not_whole_and_current(cx: &mut TestAppContext) {
    let session = test_session(cx, false);
    session.update(cx, |s, cx| {
        s.detach_store_feed();
        let rows = [schedule_row(1, "a")];
        s.publish_edit_for_test(|next| load_journal(next, rows), cx);

        let lose = |next: &mut StoreSnapshot| {
            next.connection = ConnectionState::Reconnecting { attempt: 1 };
        };
        s.publish_edit_for_test(lose, cx);
        s.jump(schedule("a"), cx);
        assert_eq!(links(s), [schedule("a")], "without a connection");

        let cut_off = |next: &mut StoreSnapshot| {
            next.connection = ConnectionState::Live;
            Arc::make_mut(&mut next.truncated_lists).insert("scheduled_tasks".to_owned(), 1);
        };
        s.publish_edit_for_test(cut_off, cx);
        s.jump(schedule("a"), cx);
        assert_eq!(links(s), [schedule("a")], "with a list that was cut off");
        assert_eq!(total_failures(s), 2);
    });
}

#[gpui::test]
fn an_agent_is_gone_once_its_tree_has_loaded_without_it(cx: &mut TestAppContext) {
    let (session, tree_gen) = waiting(cx);
    publish(cx, &session, |next| load_journal(next, [agent_row(1)]));
    publish(cx, &session, |next| {
        set_tree(next, tree_gen, InterestPhase::Live);
        add_agents(next, false);
    });
    session.read_with(cx, |s, _| {
        assert_eq!(total_failures(s), 1);
        assert_eq!(links(s), []);
    });
}

#[gpui::test]
fn an_agent_whose_tree_did_not_load_in_time_keeps_its_link(cx: &mut TestAppContext) {
    let (session, _) = waiting(cx);
    publish(cx, &session, |next| load_journal(next, [agent_row(1)]));
    pass_deadline(cx);
    session.read_with(cx, |s, _| {
        assert_eq!(total_failures(s), 1);
        assert_eq!(links(s), [jump_to(MISSION_SEARCH)]);
    });
}
