//! Paused leads after a reconnect: the banner of one batch never acts on another.

use akort_client::shadow::atlas::{AGENT_CLIENT, AGENT_QUALITY};
use gpui::{MouseButton, MouseDownEvent, MouseUpEvent, TestAppContext, point, px};

use super::*;

fn shown(app: &Center) -> Option<String> {
    app.read(|s| s.shown_recovery_banner().map(|batch| batch.recovery_id))
}

/// Two reconnects over the thread; returns the newer batch, whose banner shows, and the older one.
fn open(cx: &mut TestAppContext) -> (Center, String, String) {
    let mut app = Center::open(cx);
    for (count, lead) in [(1, AGENT_CLIENT), (2, AGENT_QUALITY)] {
        app.inject(ScenarioInput::AdvanceClock { seconds: 60 });
        app.inject(ScenarioInput::LinkUp {
            recovery_paused: vec![lead.to_owned()],
        });
        app.wait(move |s| s.snapshot.recovery_batches.len() == count);
    }
    let newer = shown(&app).expect("a banner");
    let older = app.read(|s| {
        let mut ids = s.snapshot.recovery_batches.keys();
        ids.find(|id| **id != newer).expect("another batch").clone()
    });
    (app, newer, older)
}

/// Inside Dismiss, the last button of the banner, which ends 16 px before the window's edge.
fn dismiss_button() -> Point<Pixels> {
    point(px(1512.0 - 16.0 - 12.0 - 20.0), px(40.0 + 8.0 + 20.0))
}

fn remove(snapshot: &mut StoreSnapshot, batch: &str) {
    Arc::make_mut(&mut snapshot.recovery_batches).remove(batch);
}

/// A batch leaves the snapshot, and the click still meets the frame that shows it.
fn click_after_it_left(app: &mut Center, batch: &str) {
    let session = app.session.clone();
    app.vcx.update(|window, cx| {
        session.update(cx, |s, cx| {
            s.detach_store_feed();
            s.publish_edit_for_test(|snapshot| remove(snapshot, batch), cx);
        });
        let (position, button) = (dismiss_button(), MouseButton::Left);
        let down = MouseDownEvent {
            position,
            button,
            click_count: 1,
            ..Default::default()
        };
        let up = MouseUpEvent {
            position,
            button,
            click_count: 1,
            ..Default::default()
        };
        window.dispatch_event(gpui::PlatformInput::MouseDown(down), cx);
        window.dispatch_event(gpui::PlatformInput::MouseUp(up), cx);
    });
    app.vcx.run_until_parked();
}

#[gpui::test]
fn dismissing_one_batch_shows_the_waiting_one_at_once(cx: &mut TestAppContext) {
    let (mut app, newer, older) = open(cx);
    app.click_at(dismiss_button());
    assert_eq!(shown(&app), Some(older.clone()));
    app.click_at(dismiss_button());
    assert_eq!(shown(&app), None);
    assert_ne!(newer, older);
}

#[gpui::test]
fn a_click_on_the_banner_of_a_batch_that_left_never_dismisses_the_next(cx: &mut TestAppContext) {
    let (mut app, newer, older) = open(cx);
    click_after_it_left(&mut app, &newer);
    assert_eq!(shown(&app), Some(older.clone()));
    assert!(app.read(|s| !s.snapshot.dismissed_recoveries.contains(&older)));
    app.click_at(dismiss_button());
    assert_eq!(shown(&app), None, "its own banner dismisses it");
}

#[gpui::test]
fn a_press_that_began_on_one_batch_does_not_dismiss_the_next(cx: &mut TestAppContext) {
    let (mut app, newer, older) = open(cx);
    let (place, left) = (dismiss_button(), MouseButton::Left);
    app.vcx
        .simulate_mouse_down(place, left, Modifiers::default());
    app.edit(|snapshot| remove(snapshot, &newer));
    app.vcx.simulate_mouse_up(place, left, Modifiers::default());
    app.vcx.run_until_parked();
    assert_eq!(shown(&app), Some(older));
}

#[gpui::test]
fn a_late_click_on_the_last_batch_leaves_nothing_behind(cx: &mut TestAppContext) {
    let (mut app, newer, older) = open(cx);
    app.edit(|snapshot| remove(snapshot, &older));
    click_after_it_left(&mut app, &newer);
    assert_eq!(shown(&app), None);
    assert!(app.read(|s| s.toasts.is_empty() && s.center.log.is_empty()));
    app.edit(|_| {});
    let seen = app.read(|s| s.center.seen_recoveries.clone());
    assert!(!seen.contains(&newer), "an id that left is forgotten");
}
