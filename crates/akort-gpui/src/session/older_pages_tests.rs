use akort_client::{OlderState, StoreSnapshot};
use gpui::{Entity, TestAppContext};

use super::*;
use crate::v1;
use crate::views::test_support::test_session;

const THREAD: &str = "thread-long";

fn snapshot(first: u64, change: impl FnOnce(&mut OlderState)) -> StoreSnapshot {
    let mut snapshot = StoreSnapshot::default();
    for ordinal in first..first + 3 {
        let item = v1::TranscriptItem {
            thread_id: THREAD.to_owned(),
            ordinal,
            ..Default::default()
        };
        Arc::make_mut(&mut snapshot.transcript).insert(format!("m-{ordinal}"), item);
    }
    let mut older = OlderState::default();
    older.has_more = true;
    change(&mut older);
    snapshot.set_thread_older(THREAD, older);
    snapshot
}

fn open(snapshot: StoreSnapshot, cx: &mut TestAppContext) -> Entity<DesktopSession> {
    let session = test_session(cx, true);
    show(&session, snapshot, cx);
    session
}

fn show(session: &Entity<DesktopSession>, snapshot: StoreSnapshot, cx: &mut TestAppContext) {
    session.update(cx, |session, _| {
        session.detach_store_feed();
        session.snapshot = Arc::new(snapshot);
    });
}

fn status(session: &Entity<DesktopSession>, cx: &TestAppContext) -> OlderStatus {
    session.read_with(cx, |session, _| session.older_status(THREAD))
}

fn settle(
    session: &Entity<DesktopSession>,
    outcome: Result<LoadOlder, &str>,
    cx: &mut TestAppContext,
) -> OlderStatus {
    session.update(cx, |session, cx| {
        session.request_older(THREAD, OlderTrigger::Button, cx);
        assert_eq!(session.older_status(THREAD), OlderStatus::Loading);
        let outcome = outcome.map_err(str::to_owned);
        session.settle_older(THREAD, OlderTrigger::Button, outcome, cx);
    });
    status(session, cx)
}

#[gpui::test]
fn the_window_says_what_is_above_it(cx: &mut TestAppContext) {
    let session = open(snapshot(10, |_| ()), cx);
    assert_eq!(status(&session, cx), OlderStatus::More);
    show(&session, snapshot(10, |older| older.loading = true), cx);
    assert_eq!(status(&session, cx), OlderStatus::Loading);
    show(
        &session,
        snapshot(10, |older| older.error = Some("no link".into())),
        cx,
    );
    assert_eq!(status(&session, cx), OlderStatus::Failed("no link".into()));
    let mut start = snapshot(1, |older| older.has_more = false);
    show(&session, start.clone(), cx);
    assert_eq!(status(&session, cx), OlderStatus::Start);
    start.set_thread_stale(THREAD, true);
    show(&session, start, cx);
    assert_eq!(
        status(&session, cx),
        OlderStatus::Unknown,
        "no page confirmed it"
    );
    show(&session, StoreSnapshot::default(), cx);
    assert_eq!(status(&session, cx), OlderStatus::Unknown);
}

#[gpui::test]
fn outcomes_that_leave_nothing_to_say_give_the_button_back(cx: &mut TestAppContext) {
    let session = open(snapshot(10, |_| ()), cx);
    for outcome in [
        LoadOlder::Loaded { rows: 3 },
        LoadOlder::NothingOlder,
        LoadOlder::AlreadyLoading,
        LoadOlder::Superseded,
    ] {
        assert_eq!(
            settle(&session, Ok(outcome), cx),
            OlderStatus::More,
            "{outcome:?}"
        );
    }
}

#[gpui::test]
fn a_failure_the_window_does_not_record_shows_until_its_top_changes(cx: &mut TestAppContext) {
    let session = open(snapshot(10, |_| ()), cx);
    let failed = OlderStatus::Failed("task died".into());
    assert_eq!(settle(&session, Err("task died"), cx), failed);
    show(&session, snapshot(7, |_| ()), cx);
    assert_eq!(status(&session, cx), OlderStatus::More);
    show(&session, snapshot(10, |_| ()), cx);
    assert_eq!(
        settle(&session, Ok(LoadOlder::Loaded { rows: 3 }), cx),
        OlderStatus::More,
        "a retry forgets it"
    );
}

#[gpui::test]
fn a_thread_that_is_not_resident_keeps_the_request_until_a_page_confirms_it(
    cx: &mut TestAppContext,
) {
    let session = open(snapshot(10, |_| ()), cx);
    let due = |session: &Entity<DesktopSession>, cx: &TestAppContext| {
        session.read_with(cx, |session, _| session.due_older_request(THREAD))
    };
    assert_eq!(
        settle(&session, Ok(LoadOlder::NotResident), cx),
        OlderStatus::Waiting
    );
    assert_eq!(due(&session, cx), None, "the same window");
    let mut stale = snapshot(10, |_| ());
    stale.set_thread_stale(THREAD, true);
    show(&session, stale, cx);
    assert_eq!(due(&session, cx), None, "a live row is no confirmation");
    show(&session, snapshot(10, |_| ()), cx);
    assert_eq!(due(&session, cx), Some(OlderTrigger::Button));
    session.update(cx, |session, cx| {
        session.request_older(THREAD, OlderTrigger::Button, cx);
    });
    assert_eq!(due(&session, cx), None, "asked once");
}

#[gpui::test]
fn a_thread_closed_meanwhile_leaves_nothing_behind(cx: &mut TestAppContext) {
    for outcome in [Ok(LoadOlder::NotResident), Err("link down".to_owned())] {
        let session = open(snapshot(10, |_| ()), cx);
        session.update(cx, |session, cx| {
            session.request_older(THREAD, OlderTrigger::Scroll, cx);
            session.snapshot = Arc::default();
            session.settle_older(THREAD, OlderTrigger::Scroll, outcome, cx);
            assert!(session.older.0.is_empty());
        });
    }
}
