//! What each kind of failure sets, logs and shows, and how long its toast stays.

mod sites;

use std::time::Duration;

use gpui::{Entity, TestAppContext};

use super::{ErrorOwner, Failure, FailureToast};
use crate::command_center::Jump;
use crate::session::notice_log::MAX_LOG_ENTRIES;
use crate::session::{DesktopSession, ToastKind};
use crate::test_support::test_session;

fn quiet_session(cx: &mut TestAppContext) -> Entity<DesktopSession> {
    let session = test_session(cx, false);
    session.update(cx, |s, _| s.detach_store_feed());
    session
}

fn wait(cx: &mut TestAppContext, by: Duration) {
    cx.executor().advance_clock(by);
    cx.run_until_parked();
}

#[gpui::test]
fn each_constructor_has_exactly_its_effects(cx: &mut TestAppContext) {
    let detail = || Some("offline".to_owned());
    for (name, failure, inline, toasts, entries) in [
        (
            "action",
            Failure::action("Send", detail()),
            "Send: offline",
            1,
            1,
        ),
        (
            "action without a reason",
            Failure::action("Send", None),
            "Send",
            1,
            1,
        ),
        ("read", Failure::read("Send"), "Send", 0, 1),
        ("shown", Failure::shown("Send"), "Send", 0, 1),
        ("input", Failure::input("Send"), "Send", 0, 0),
        (
            "input, as a toast",
            Failure::input("Send").with_toast(),
            "Send",
            1,
            0,
        ),
    ] {
        let session = quiet_session(cx);
        session.update(cx, |s, cx| {
            s.status_notice = Some("Sending".into());
            s.report_failure(failure, cx);
            assert_eq!(s.last_error.as_deref(), Some(inline), "{name}");
            assert!(s.status_notice.is_none(), "{name}");
            assert_eq!(s.toasts.len(), toasts, "{name}");
            assert!(s.toasts.iter().all(|t| t.kind == ToastKind::Error));
            assert_eq!(s.center.log.len(), entries, "{name}");
            assert!(s.center.log.iter().all(|e| e.unread && e.times == 1));
        });
    }
}

#[gpui::test]
fn a_failure_can_leave_the_inline_error_alone(cx: &mut TestAppContext) {
    let session = quiet_session(cx);
    session.update(cx, |s, cx| {
        s.set_last_error_for_test(Some("before".to_owned()));
        let failure = Failure {
            inline_error: false,
            toast: FailureToast::None,
            ..Failure::read("Later")
        };
        s.report_failure(failure, cx);
        assert_eq!(s.last_error.as_deref(), Some("before"));
        assert_eq!(s.center.log.len(), 1);
    });
}

#[gpui::test]
fn one_call_gives_one_entry_and_one_toast(cx: &mut TestAppContext) {
    let session = quiet_session(cx);
    session.update(cx, |s, cx| {
        s.jump(Jump::Thread("gone".to_owned()), cx);
        assert_eq!((s.center.log.len(), s.toasts.len()), (1, 1));
        s.push_error_toast("Upload failed", Some("offline".into()), cx);
        assert_eq!((s.center.log.len(), s.toasts.len()), (2, 2));
        assert_eq!(s.last_error.as_deref(), Some("Upload failed: offline"));
    });
}

#[gpui::test]
fn a_repeat_counts_up_on_top_and_is_unread_again(cx: &mut TestAppContext) {
    let session = quiet_session(cx);
    session.update(cx, |s, cx| {
        let send = || Failure::action("Send", Some("offline".to_owned()));
        s.report_failure_at(send(), 1_000, cx);
        let first = s.center.log[0].id;
        s.report_failure_at(Failure::read("Other"), 2_000, cx);
        let log = std::sync::Arc::make_mut(&mut s.center.log);
        log.iter_mut().for_each(|e| e.unread = false);

        s.report_failure_at(send(), 3_000, cx);
        let log = &s.center.log;
        assert_eq!(log.len(), 2);
        let top = (log[0].title.as_str(), log[0].times, log[0].at_ms);
        assert_eq!(top, ("Send", 2, 3_000));
        assert_ne!(log[0].id, first, "a view has to report it as a new row");
        assert!(log[0].unread && !log[1].unread);
        assert_eq!(s.toasts.len(), 1, "the newer toast replaces the older one");

        s.report_failure_at(
            Failure::action("Send", Some("refused".to_owned())),
            4_000,
            cx,
        );
        assert_eq!(s.center.log.len(), 3, "another reason is another entry");
    });
}

#[gpui::test]
fn the_log_keeps_the_newest_entries(cx: &mut TestAppContext) {
    let session = quiet_session(cx);
    session.update(cx, |s, cx| {
        for n in 0..MAX_LOG_ENTRIES + 5 {
            s.report_failure_at(Failure::read(format!("Read {n}")), n as i64, cx);
        }
        let log = &s.center.log;
        assert_eq!(log.len(), MAX_LOG_ENTRIES);
        assert_eq!(log[0].title, format!("Read {}", MAX_LOG_ENTRIES + 4));
        assert_eq!(log[MAX_LOG_ENTRIES - 1].title, "Read 5");
    });
}

#[gpui::test]
fn an_error_toast_leaves_after_eight_seconds_but_not_while_hovered(cx: &mut TestAppContext) {
    let session = quiet_session(cx);
    let shown = |cx: &mut TestAppContext| session.read_with(cx, |s, _| s.toasts.len());
    session.update(cx, |s, cx| s.push_error_toast("Send", None, cx));
    wait(cx, Duration::from_millis(7_900));
    assert_eq!(shown(cx), 1);
    wait(cx, Duration::from_millis(200));
    assert_eq!(shown(cx), 0);
    session.read_with(cx, |s, _| assert!(s.center.log[0].unread, "still unread"));

    session.update(cx, |s, cx| s.push_error_toast("Send", None, cx));
    let id = session.read_with(cx, |s, _| s.toasts[0].id);
    wait(cx, Duration::from_secs(5));
    session.update(cx, |s, cx| s.set_toast_hovered(id, true, cx));
    wait(cx, Duration::from_secs(20));
    assert_eq!(shown(cx), 1, "the pointer is on it");
    session.update(cx, |s, cx| s.set_toast_hovered(id, false, cx));
    wait(cx, Duration::from_millis(2_900));
    assert_eq!(shown(cx), 1, "three of its eight seconds were left");
    wait(cx, Duration::from_millis(200));
    assert_eq!(shown(cx), 0);
}

#[gpui::test]
fn clear_error_of_clears_only_the_matching_owner(cx: &mut TestAppContext) {
    let session = quiet_session(cx);
    let a = ErrorOwner::PrGuide {
        environment_id: "local".into(),
        pr_id: "pr-a".into(),
    };
    let b = ErrorOwner::PrGuide {
        environment_id: "local".into(),
        pr_id: "pr-b".into(),
    };
    session.update(cx, |s, cx| {
        s.report_failure(Failure::shown("offline").with_owner(a.clone()), cx);
        s.report_failure(Failure::shown("offline").with_owner(b.clone()), cx);
        s.clear_error_of(&a);
        assert_eq!(s.last_error.as_deref(), Some("offline"));
        s.clear_error_of(&b);
        assert_eq!(s.last_error, None);

        s.report_failure(Failure::shown("offline").with_owner(a.clone()), cx);
        s.report_failure(Failure::shown("offline"), cx);
        s.clear_error_of(&a);
        assert_eq!(
            s.last_error.as_deref(),
            Some("offline"),
            "an unowned failure replaces the previous owner"
        );
    });
}
