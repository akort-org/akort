//! How long toasts stay, with and without the pointer on them.

use gpui::{Entity, TestAppContext};

use super::*;
use crate::test_support::test_session;

fn quiet_session(cx: &mut TestAppContext) -> Entity<DesktopSession> {
    let session = test_session(cx, false);
    session.update(cx, |s, _| s.detach_store_feed());
    session
}

fn wait(cx: &mut TestAppContext, millis: u64) {
    cx.executor().advance_clock(Duration::from_millis(millis));
    cx.run_until_parked();
}

fn push(session: &Entity<DesktopSession>, kind: ToastKind, cx: &mut TestAppContext) -> u64 {
    session.update(cx, |s, cx| {
        s.push_toast(kind, "A toast", None, None, None, cx)
    })
}

fn shown(session: &Entity<DesktopSession>, cx: &TestAppContext) -> Vec<u64> {
    session.read_with(cx, |s, _| s.toasts.iter().map(|t| t.id).collect())
}

fn hover_stack(session: &Entity<DesktopSession>, hovered: bool, cx: &mut TestAppContext) {
    session.update(cx, |s, cx| s.set_toast_stack_hovered(hovered, cx));
}

#[gpui::test]
fn no_toast_leaves_under_the_pointer_and_each_goes_on_with_what_it_had_left(
    cx: &mut TestAppContext,
) {
    let session = quiet_session(cx);
    let error = push(&session, ToastKind::Error, cx);
    wait(cx, 3_000);
    let info = push(&session, ToastKind::Info, cx);
    wait(cx, 3_000);
    hover_stack(&session, true, cx);
    let undo = push(&session, ToastKind::Undo, cx);
    wait(cx, 60_000);
    assert_eq!(shown(&session, cx), [error, info, undo]);

    hover_stack(&session, false, cx);
    wait(cx, 400);
    assert_eq!(shown(&session, cx), [error, info, undo]);
    wait(cx, 200);
    assert_eq!(shown(&session, cx), [error, undo], "half a second was left");
    wait(cx, 1_500);
    assert_eq!(shown(&session, cx), [undo], "two seconds were left");
    wait(cx, 2_800);
    assert_eq!(shown(&session, cx), [undo]);
    wait(cx, 200);
    assert!(
        shown(&session, cx).is_empty(),
        "its five seconds began late"
    );
}

#[gpui::test]
fn the_pointer_on_one_toast_holds_the_others_until_it_goes_or_that_one_does(
    cx: &mut TestAppContext,
) {
    let session = quiet_session(cx);
    for dismiss in [false, true] {
        let (one, other) = (
            push(&session, ToastKind::Error, cx),
            push(&session, ToastKind::Undo, cx),
        );
        session.update(cx, |s, cx| s.set_toast_hovered(one, true, cx));
        wait(cx, 60_000);
        assert_eq!(shown(&session, cx), [one, other]);
        session.update(cx, |s, cx| match dismiss {
            true => s.dismiss_toast(one, cx),
            false => s.set_toast_hovered(one, false, cx),
        });
        wait(cx, 8_100);
        assert!(shown(&session, cx).is_empty(), "dismissed: {dismiss}");
    }
}

#[gpui::test]
fn the_surplus_goes_when_the_pointer_leaves(cx: &mut TestAppContext) {
    let session = quiet_session(cx);
    let first: Vec<u64> = (0..5)
        .map(|_| push(&session, ToastKind::Error, cx))
        .collect();
    hover_stack(&session, true, cx);
    let later: Vec<u64> = (0..2)
        .map(|_| push(&session, ToastKind::Error, cx))
        .collect();
    assert_eq!(shown(&session, cx), [&first[..], &later[..]].concat());
    hover_stack(&session, false, cx);
    assert_eq!(shown(&session, cx), [&first[2..], &later[..]].concat());
}

#[gpui::test]
fn a_flood_drops_the_oldest_toast_that_is_not_under_the_pointer(cx: &mut TestAppContext) {
    let session = quiet_session(cx);
    let pointed = push(&session, ToastKind::Error, cx);
    hover_stack(&session, true, cx);
    session.update(cx, |s, cx| s.set_toast_hovered(pointed, true, cx));
    let flood: Vec<u64> = (0..40)
        .map(|_| push(&session, ToastKind::Error, cx))
        .collect();
    let mut expected = vec![pointed];
    expected.extend(&flood[flood.len() - (MAX_HELD_TOASTS - 1)..]);
    assert_eq!(shown(&session, cx), expected);
}

#[gpui::test]
fn a_stack_that_empties_under_the_pointer_does_not_hold_the_next_toast(cx: &mut TestAppContext) {
    let session = quiet_session(cx);
    let last = push(&session, ToastKind::Error, cx);
    hover_stack(&session, true, cx);
    session.update(cx, |s, cx| s.dismiss_toast(last, cx));
    hover_stack(&session, true, cx);
    push(&session, ToastKind::Error, cx);
    wait(cx, 8_100);
    assert!(shown(&session, cx).is_empty());
}

#[gpui::test]
fn a_release_lets_every_toast_go_on(cx: &mut TestAppContext) {
    let session = quiet_session(cx);
    let toast = push(&session, ToastKind::Error, cx);
    push(&session, ToastKind::Undo, cx);
    hover_stack(&session, true, cx);
    session.update(cx, |s, cx| {
        s.set_toast_hovered(toast, true, cx);
        s.release_toasts(cx);
    });
    wait(cx, 8_100);
    assert!(shown(&session, cx).is_empty());
}
