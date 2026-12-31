//! Held failure toasts while Recent is on screen, arriving, or out of sight.

use super::super::HOLD_TOAST;
use super::*;
use crate::command_center::RecentFilter;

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
    type Edit = fn(&mut RecentOnScreen);
    let edits: [(&str, Edit); 10] = [
        ("cut off sideways", |l| {
            l.visible = Some(rect(0.0, 100.0, 100.0, 192.0));
        }),
        ("scrolled away", |l| {
            l.first_row = Some(rect(0.0, 0.0, 320.0, 44.0));
        }),
        ("only the heading is visible", |l| {
            l.first_row = Some(rect(0.0, 280.0, 320.0, 44.0));
        }),
        ("no row was drawn", |l| l.first_row = None),
        ("filtered out", |l| l.query.filter = RecentFilter::Routes),
        ("beyond the limit", |l| l.query.limit = Some(0)),
        ("only a project is listed", |l| {
            l.query.project = Some("p1".to_owned());
        }),
        ("another window is active", |l| l.window_active = false),
        ("covered", |l| l.covered = true),
        ("under a banner", |l| {
            l.covers = vec![rect(100.0, 90.0, 300.0, 100.0)];
        }),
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
fn an_error_waits_for_the_first_frame_that_counts_while_the_list_arrives(cx: &mut TestAppContext) {
    let arriving = || RecentOnScreen {
        arriving: true,
        ..list()
    };
    type End = fn(&mut DesktopSession, &mut gpui::Context<DesktopSession>);
    let ends: [(&str, usize, End); 4] = [
        ("its row shows", 0, |s, cx| {
            let row = s.center.log[0].id;
            s.set_recent_on_screen(list());
            s.note_exposed(events([EventKey::Device(row)]), cx);
        }),
        ("its row does not show", 1, |s, cx| {
            s.set_recent_on_screen(list());
            s.note_exposed(ExposedRows::default(), cx);
        }),
        ("the list closes", 1, |s, cx| {
            s.clear_recent_on_screen(RecentSurface::Drawer, cx);
        }),
        ("a layer covers the list", 1, |s, cx| {
            s.set_recent_on_screen(RecentOnScreen {
                arriving: true,
                covered: true,
                ..list()
            });
            s.note_exposed(ExposedRows::default(), cx);
        }),
    ];
    for (name, toasts, end) in ends {
        let session = session_with(cx, Vec::new());
        session.update(cx, |s, cx| {
            s.set_recent_on_screen(arriving());
            fail_now(s, "Send", cx);
            s.set_recent_on_screen(arriving());
            s.note_exposed(ExposedRows::default(), cx);
            assert!(s.toasts.is_empty(), "{name}: too early");
            end(s, cx);
            assert_eq!(s.toasts.len(), toasts, "{name}");
        });
        wait(cx, HOLD_TOAST);
        assert_eq!(toast_ids(cx, &session).len(), toasts, "{name}, later");
    }
}
