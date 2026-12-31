//! Which rows count as seen, which errors become toasts, and the marks that remain.

mod marks;

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use akort_client::{ActivityFeed, StoreSnapshot};
use gpui::{Entity, TestAppContext, px};

use super::{RecentOnScreen, RecentSurface};
use crate::command_center::{EventKey, RecentFilter, RecentQuery, pulse, recent};
use crate::session::{DesktopSession, ExposedRows, Failure};
use crate::test_support::test_session;
use crate::v1;

/// 12 May 2026.
const BASE_S: i64 = 1_778_544_000;
const NOW_MS: i64 = BASE_S * 1_000;

fn row_id(cursor: u64) -> String {
    format!("{cursor:020}-{cursor:032x}")
}

/// A failed agent of `mission`, `after_s` seconds after `BASE_S`.
fn failed_agent(cursor: u64, mission: &str, after_s: i64) -> v1::ActivityEvent {
    let at = chrono::DateTime::from_timestamp(BASE_S + after_s, 0);
    v1::ActivityEvent {
        r#ref: Some(v1::Ref {
            kind: "activity".to_owned(),
            id: row_id(cursor),
            ..Default::default()
        }),
        kind: Some(v1::ActivityKind::AgentFailed as i32),
        severity: Some(v1::ActivitySeverity::Error as i32),
        occurred_at: Some(akort_proto::utc_to_timestamp(at.expect("a valid time"))),
        mission_id: Some(mission.to_owned()),
        count: 1,
        ..Default::default()
    }
}

fn set_rows(next: &mut StoreSnapshot, rows: impl IntoIterator<Item = v1::ActivityEvent>) {
    let rows = rows.into_iter().map(|row| {
        let id = row.r#ref.as_ref().expect("a ref").id.clone();
        (id, row)
    });
    let mut feed = ActivityFeed::default();
    feed.rows = rows.collect();
    feed.loads = 1;
    next.activity = Arc::new(feed);
}

fn session_with(cx: &mut TestAppContext, rows: Vec<v1::ActivityEvent>) -> Entity<DesktopSession> {
    let session = test_session(cx, false);
    session.update(cx, |s, cx| {
        s.detach_store_feed();
        s.publish_edit_for_test(|next| set_rows(next, rows), cx);
    });
    cx.run_until_parked();
    session
}

/// Four whole rows fit: 44 px high, 48 px apart.
fn list() -> RecentOnScreen {
    RecentOnScreen {
        surface: RecentSurface::Drawer,
        query: RecentQuery::default(),
        first_row_top: Some(px(100.0)),
        row_height: px(44.0),
        row_stride: px(48.0),
        row_width: px(320.0),
        visible_width: px(320.0),
        visible: Some((px(100.0), px(292.0))),
        window_active: true,
        covered: false,
    }
}

fn events(keys: impl IntoIterator<Item = EventKey>) -> ExposedRows {
    ExposedRows {
        events: keys.into_iter().collect(),
        ..Default::default()
    }
}

fn requests(ids: &[&str]) -> ExposedRows {
    ExposedRows {
        requests: ids.iter().map(|id| (*id).to_owned()).collect(),
        ..Default::default()
    }
}

fn fail_now(session: &mut DesktopSession, title: &str, cx: &mut gpui::Context<DesktopSession>) {
    session.report_failure_at(Failure::action(title, None), NOW_MS, cx);
}

fn toast_ids(cx: &mut TestAppContext, session: &Entity<DesktopSession>) -> Vec<u64> {
    session.read_with(cx, |s, _| s.toasts.iter().map(|t| t.id).collect())
}

fn wait(cx: &mut TestAppContext, by: Duration) {
    cx.executor().advance_clock(by);
    cx.run_until_parked();
}

#[test]
fn a_row_is_shown_when_half_of_its_place_is_inside() {
    let at = |first: f32, index| {
        let list = RecentOnScreen {
            first_row_top: Some(px(first)),
            ..list()
        };
        list.shows_row(index)
    };
    assert!(at(100.0, 0) && at(100.0, 3));
    assert!(!at(100.0, 4), "below the area");
    assert!(at(78.0, 0), "exactly half above");
    assert!(!at(77.0, 0));
    assert!(at(270.0, 0), "exactly half below");
    assert!(!at(271.0, 0));
    let low = RecentOnScreen {
        visible: Some((px(100.0), px(121.0))),
        ..list()
    };
    assert!(!low.shows_row(0), "a scroll area lower than half a row");
    let cut_off = |visible: f32| {
        let list = RecentOnScreen {
            visible_width: px(visible),
            ..list()
        };
        list.shows_row(0)
    };
    assert!(cut_off(160.0), "exactly half of its width");
    assert!(!cut_off(159.0));
}

#[gpui::test]
fn an_error_painted_in_the_next_frame_needs_no_toast(cx: &mut TestAppContext) {
    let session = session_with(cx, Vec::new());
    session.update(cx, |s, cx| {
        s.set_recent_on_screen(list());
        fail_now(s, "Send", cx);
        assert!(s.toasts.is_empty(), "it waits for the frame");
        let key = EventKey::Device(s.center.log[0].id);
        s.note_exposed(events([key]), cx);
        assert!(!s.center.log[0].unread);
    });
    wait(cx, Duration::from_secs(1));
    session.read_with(cx, |s, _| assert!(s.toasts.is_empty()));
}

#[gpui::test]
fn an_error_missing_in_the_next_frame_becomes_a_toast(cx: &mut TestAppContext) {
    let session = session_with(cx, Vec::new());
    session.update(cx, |s, cx| {
        s.set_recent_on_screen(list());
        fail_now(s, "Send", cx);
        s.note_exposed(ExposedRows::default(), cx);
        assert_eq!(s.toasts.len(), 1);
        assert!(s.center.log[0].unread);
    });
    let shown = toast_ids(cx, &session);
    wait(cx, Duration::from_millis(300));
    assert_eq!(toast_ids(cx, &session), shown, "the same toast, told once");
}

#[gpui::test]
fn a_repeat_does_not_put_off_the_toast(cx: &mut TestAppContext) {
    let session = session_with(cx, Vec::new());
    session.update(cx, |s, cx| {
        s.set_recent_on_screen(list());
        fail_now(s, "Send", cx);
    });
    wait(cx, Duration::from_millis(240));
    session.update(cx, |s, cx| fail_now(s, "Send", cx));
    assert!(toast_ids(cx, &session).is_empty());
    wait(cx, Duration::from_millis(20));
    let shown = toast_ids(cx, &session);
    assert_eq!(shown.len(), 1, "260 ms after the first occurrence");
    wait(cx, Duration::from_millis(500));
    assert_eq!(toast_ids(cx, &session), shown);
}

#[gpui::test]
fn of_two_held_errors_only_the_one_not_painted_becomes_a_toast(cx: &mut TestAppContext) {
    let session = session_with(cx, Vec::new());
    session.update(cx, |s, cx| {
        s.set_recent_on_screen(list());
        fail_now(s, "Send", cx);
        fail_now(s, "Stop", cx);
        assert!(s.toasts.is_empty());
        let stop = EventKey::Device(s.center.log[0].id);
        s.note_exposed(events([stop]), cx);
        assert_eq!(s.toasts.len(), 1);
        assert_eq!(s.toasts[0].title, "Send");
        let unread = |title: &str| s.center.log.iter().any(|e| e.title == title && e.unread);
        assert!(unread("Send") && !unread("Stop"));
    });
    let shown = toast_ids(cx, &session);
    wait(cx, Duration::from_millis(500));
    assert_eq!(toast_ids(cx, &session), shown);
}

#[gpui::test]
fn without_a_frame_the_toast_shows_after_a_quarter_second(cx: &mut TestAppContext) {
    let session = session_with(cx, Vec::new());
    session.update(cx, |s, cx| {
        s.set_recent_on_screen(list());
        fail_now(s, "Send", cx);
    });
    wait(cx, Duration::from_millis(240));
    session.read_with(cx, |s, _| assert!(s.toasts.is_empty()));
    wait(cx, Duration::from_millis(20));
    session.read_with(cx, |s, _| assert_eq!(s.toasts.len(), 1));
}

#[gpui::test]
fn closing_the_list_shows_what_was_held(cx: &mut TestAppContext) {
    let session = session_with(cx, Vec::new());
    session.update(cx, |s, cx| {
        s.set_recent_on_screen(list());
        fail_now(s, "Send", cx);
        s.clear_recent_on_screen(RecentSurface::Page, cx);
        assert!(s.toasts.is_empty(), "the drawer is still open");
        s.clear_recent_on_screen(RecentSurface::Drawer, cx);
        assert_eq!(s.toasts.len(), 1);
        fail_now(s, "Stop", cx);
        assert_eq!(s.toasts.len(), 2, "no list is on screen");
    });
}

#[gpui::test]
fn an_error_that_lands_out_of_sight_shows_its_toast_at_once(cx: &mut TestAppContext) {
    let edits: [(&str, fn(&mut RecentOnScreen)); 9] = [
        ("cut off sideways", |l| l.visible_width = px(100.0)),
        ("scrolled away", |l| l.first_row_top = Some(px(0.0))),
        ("only the heading is visible", |l| {
            l.first_row_top = Some(px(280.0));
        }),
        ("no row was drawn", |l| l.first_row_top = None),
        ("filtered out", |l| l.query.filter = RecentFilter::Routes),
        ("beyond the limit", |l| l.query.limit = Some(0)),
        ("only a project is listed", |l| {
            l.query.project = Some("p1".to_owned());
        }),
        ("another window is active", |l| l.window_active = false),
        ("covered", |l| l.covered = true),
    ];
    for (name, edit) in edits {
        let session = session_with(cx, Vec::new());
        session.update(cx, |s, cx| {
            let mut list = list();
            edit(&mut list);
            s.set_recent_on_screen(list);
            fail_now(s, "Send", cx);
            assert_eq!(s.toasts.len(), 1, "{name}");
        });
    }
}

#[gpui::test]
fn rows_of_a_host_whose_clock_runs_ahead_push_an_error_out_of_sight(cx: &mut TestAppContext) {
    let ahead = (1..=20).map(|n| failed_agent(n, &format!("mission-{n}"), 60));
    let session = session_with(cx, ahead.collect());
    session.update(cx, |s, cx| {
        s.set_recent_on_screen(list());
        fail_now(s, "Send", cx);
        assert_eq!(s.toasts.len(), 1);
    });
}

#[gpui::test]
fn a_repeated_error_waits_for_a_frame_of_its_own(cx: &mut TestAppContext) {
    let session = session_with(cx, Vec::new());
    session.update(cx, |s, cx| {
        s.set_recent_on_screen(list());
        fail_now(s, "Send", cx);
        let first = EventKey::Device(s.center.log[0].id);
        fail_now(s, "Send", cx);
        s.note_exposed(events([first]), cx);
        assert_eq!(s.toasts.len(), 1, "that frame had the earlier row");
        assert_eq!(s.center.log[0].times, 2);
        assert!(s.center.log[0].unread);
    });
}

#[gpui::test]
fn a_folded_row_marks_all_its_keys_and_other_rows_stay_unread(cx: &mut TestAppContext) {
    let session = session_with(
        cx,
        vec![
            failed_agent(1, "elsewhere", 0),
            failed_agent(2, "live", 10),
            failed_agent(3, "live", 20),
        ],
    );
    session.update(cx, |s, cx| {
        let items = recent::items(s, &RecentQuery::default());
        assert_eq!((items.len(), items[0].keys.len()), (2, 2));
        assert_eq!(pulse(s).unread_failures, 3);
        s.note_exposed(events(items[0].keys.clone()), cx);
        s.clear_recent_on_screen(RecentSurface::Drawer, cx);
        assert_eq!(s.center.marks.read, BTreeSet::from([row_id(2), row_id(3)]));
        assert_eq!(pulse(s).unread_failures, 1);
    });
}

#[gpui::test]
fn clear_asks_again_only_about_failures_never_on_screen(cx: &mut TestAppContext) {
    let session = session_with(cx, vec![failed_agent(1, "a", 0), failed_agent(2, "b", 0)]);
    session.update(cx, |s, cx| {
        fail_now(s, "Send", cx);
        s.note_exposed(events([EventKey::Host(row_id(1))]), cx);
        let two = s.clear_recent(None, cx).expect_err("unseen failures");
        assert_eq!((two.count(), pulse(s).unread_failures), (2, 2));
        fail_now(s, "Stop", cx);
        let three = s.clear_recent(Some(&two), cx).expect_err("one more came");
        assert_eq!(three.count(), 3);
        assert_eq!(recent::items(s, &RecentQuery::default()).len(), 4);

        s.note_exposed(events([EventKey::Host(row_id(2))]), cx);
        let fewer = s.clear_recent(Some(&three), cx);
        assert_eq!(fewer, Ok(()), "all that is left was asked about");
        assert!(recent::items(s, &RecentQuery::default()).is_empty());
        assert!(s.center.log.is_empty() && s.center.marks.read.is_empty());
        assert_eq!(s.center.marks.dismissed.len(), 2);
        assert_eq!(s.clear_recent(None, cx), Ok(()));
    });
}

#[gpui::test]
fn clear_asks_again_when_the_failure_it_asked_about_repeats(cx: &mut TestAppContext) {
    let session = session_with(cx, Vec::new());
    session.update(cx, |s, cx| {
        fail_now(s, "Send", cx);
        let first = s.clear_recent(None, cx).expect_err("never on screen");
        fail_now(s, "Send", cx);
        let again = s.clear_recent(Some(&first), cx);
        let again = again.expect_err("this occurrence is new");
        assert_eq!((first.count(), again.count()), (1, 1));
        assert_eq!(s.center.log.len(), 1);
        assert_eq!(s.clear_recent(Some(&again), cx), Ok(()));
        assert!(s.center.log.is_empty());
    });
}

#[gpui::test]
fn dismissing_a_row_takes_its_toast_and_leaves_the_others(cx: &mut TestAppContext) {
    let session = session_with(cx, vec![failed_agent(1, "a", 0), failed_agent(2, "b", 0)]);
    session.update(cx, |s, cx| {
        fail_now(s, "Send", cx);
        let device = EventKey::Device(s.center.log[0].id);
        let unknown = EventKey::Host(row_id(99));
        s.dismiss_event(&[EventKey::Host(row_id(1)), device, unknown], cx);
        assert!(s.center.log.is_empty() && s.toasts.is_empty());
        assert_eq!(s.center.marks.dismissed, BTreeSet::from([row_id(1)]));
        assert_eq!(recent::items(s, &RecentQuery::default()).len(), 1);
    });
}

#[gpui::test]
fn only_a_banner_that_was_on_screen_does_not_return(cx: &mut TestAppContext) {
    let session = session_with(cx, Vec::new());
    session.update(cx, |s, cx| {
        let prompt = |id: &str, surface: v1::PromptSurface| {
            let request = v1::OwnerRequest {
                r#ref: Some(v1::Ref {
                    id: id.to_owned(),
                    ..Default::default()
                }),
                body: Some(v1::owner_request::Body::ActionPrompt(
                    v1::ActionPromptBody {
                        title: id.to_owned(),
                        surface: Some(surface as i32),
                        ..Default::default()
                    },
                )),
                ..Default::default()
            };
            (id.to_owned(), request)
        };
        let rows = [
            prompt("banner", v1::PromptSurface::Banner),
            prompt("modal", v1::PromptSurface::Modal),
        ];
        s.publish_edit_for_test(
            |next| next.requests = Arc::new(rows.into_iter().collect()),
            cx,
        );
        s.note_exposed(requests(&["modal"]), cx);
        assert!(s.active_action_prompt_banner().is_some());
        assert!(s.active_action_prompt_modal().is_some(), "a dialog stays");

        s.note_exposed(requests(&["banner"]), cx);
        s.clear_recent_on_screen(RecentSurface::Drawer, cx);
        assert!(s.active_action_prompt_banner().is_none());
        assert_eq!(s.owner_requests().len(), 2, "both are still open");
    });
}

#[gpui::test]
fn a_recovery_batch_on_screen_hides_only_its_own_banner(cx: &mut TestAppContext) {
    let session = session_with(cx, Vec::new());
    session.update(cx, |s, cx| {
        s.publish_edit_for_test(
            |next| {
                let batches = ["one", "two"].map(|id| (id.to_owned(), Default::default()));
                next.recovery_batches = Arc::new(batches.into_iter().collect());
            },
            cx,
        );
        s.note_exposed(requests(&["one"]), cx);
        let seen = BTreeSet::from(["one".to_owned()]);
        assert_eq!(s.center.seen_recoveries, seen);
        assert_eq!(s.snapshot.recovery_batches.len(), 2);
    });
}

#[gpui::test]
fn marks_and_log_are_replaced_only_when_they_change(cx: &mut TestAppContext) {
    let session = session_with(cx, vec![failed_agent(1, "a", 0), failed_agent(2, "b", 0)]);
    session.update(cx, |s, cx| {
        fail_now(s, "Send", cx);
        let seen = [
            EventKey::Host(row_id(1)),
            EventKey::Device(s.center.log[0].id),
        ];
        s.note_exposed(events(seen.clone()), cx);
        s.dismiss_event(&[EventKey::Host(row_id(2))], cx);

        let (marks, log) = (s.center.marks.clone(), s.center.log.clone());
        s.note_exposed(events(seen), cx);
        s.dismiss_event(&[EventKey::Host(row_id(2)), EventKey::Device(99)], cx);
        assert!(!s.remove_manifest_failures("none", cx));
        let rows = [
            failed_agent(1, "a", 0),
            failed_agent(2, "b", 0),
            failed_agent(3, "c", 0),
        ];
        s.publish_edit_for_test(|next| set_rows(next, rows), cx);
        assert!(Arc::ptr_eq(&marks, &s.center.marks));
        assert!(Arc::ptr_eq(&log, &s.center.log));

        fail_now(s, "Stop", cx);
        s.note_exposed(events([EventKey::Host(row_id(3))]), cx);
        assert!(!Arc::ptr_eq(&marks, &s.center.marks));
        assert!(!Arc::ptr_eq(&log, &s.center.log));
    });
}
